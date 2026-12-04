use std::collections::{HashMap, HashSet};
use std::hash::{BuildHasher as _, Hash as _, Hasher as _};
use std::ops::Range;
use std::sync::{Arc, OnceLock};

use foldhash::fast::FixedState;

use hubdouble_api_gitdata::branch_rules::{self, CheckResults, MergeMethod, RequiredChecks, Via};
use hubdouble_api_gitdata::codeowners::{self, Shape};
use hubdouble_git::{Ancestry, Git, GitError, ObjectId, RefChange};
use hubdouble_model::{ApiError, Issue, IssueState, Pull, codeowners_glob_within};
use hubdouble_store::{Entity, Repos, Rows, Tx, TxMut};
use sha2::{Digest as _, Sha256};

use crate::BasePush;
use crate::reviewing;

pub(crate) type MergeStates = Rows<MergeFacts>;

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct MergeFacts {
    issue_id: i64,
    repo_id: i64,
    behind: bool,
    test_merge: Option<ObjectId>,
    merge: Option<reviewing::TestMerge>,
    closed: Option<&'static str>,
    owners: Owners,
}

const OWNER_INDEX_BYTES: usize = 4 << 20;
const WALK_BYTES: usize = 32 << 20;
const MATCHER_BYTES: usize = 32 << 20;
const COPY_LINES: usize = 1 << 16;
const LIMITS: (usize, usize, usize) = (WALK_BYTES, COPY_LINES, MATCHER_BYTES);
const DIRECT: usize = 64;
const MAX_SEGMENTS: usize = hubdouble_git::MAX_TREE_DEPTH + 1;

#[derive(Clone, Default, PartialEq, Eq)]
struct Owners {
    at: Option<(ObjectId, ObjectId)>,
    read: Option<(ObjectId, [u8; 32])>,
    rules: Option<Arc<Rules>>,
    index: Arc<OwnerIndex>,
}

#[derive(PartialEq, Eq)]
enum OwnerIndex {
    Fixed(Box<[Vec<String>]>),
    Classes(Arc<Classes>),
    Paths(Box<[Box<str>]>, PartIndex),
}

#[derive(Default)]
struct PartIndex(OnceLock<Option<Arc<Classes>>>);

impl PartialEq for PartIndex {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl Eq for PartIndex {}

impl Default for OwnerIndex {
    fn default() -> Self {
        Self::Fixed(Box::default())
    }
}

fn blob_key(blob: ObjectId) -> i64 {
    let mut prefix = [0; 8];
    prefix.copy_from_slice(&blob.0[..8]);
    i64::from_le_bytes(prefix)
}

impl Owners {
    fn parsed(&self) -> Option<ObjectId> {
        self.rules.as_ref().and(self.read).map(|(blob, _)| blob)
    }

    fn closed(self, tx: &Tx, repo: i64) -> Self {
        match OwnerIndex::closed(&self.index, self.rules.as_deref()) {
            Some(index) => Owners {
                rules: None,
                index,
                ..self
            },
            None => Owners {
                index: Arc::new(OwnerIndex::Fixed(groups_of(tx, repo, &self).into())),
                ..Owners::default()
            },
        }
    }
}

/// The owners of each changed file, from the last rule that covers it and that names only
/// owners who can write now, as GitHub skips a rule with an error. A closed pull request
/// whose index of rules passed 4 MiB keeps the owners it had when it closed.
pub(crate) fn owner_groups(tx: &Tx, issue: &Issue) -> Vec<Vec<String>> {
    tx.table::<MergeStates>()
        .get(issue.id)
        .map_or_else(Vec::new, |f| groups_of(tx, issue.repo_id, &f.owners))
}

/// [`owner_groups`] of the base tip and the head as they are now.
pub(crate) fn current_owner_groups(
    tx: &Tx,
    git: &Git,
    issue: &Issue,
) -> Result<Vec<Vec<String>>, ApiError> {
    let p = crate::state::pull(issue)?;
    let at = (base_tip(git, tx, p)?, p.head.sha.parse()?);
    let owners = owners(
        git,
        tx,
        issue.repo_id,
        at,
        &mut PushMemo::default(),
        Owners::default(),
    )?;
    Ok(groups_of(tx, issue.repo_id, &owners))
}

fn groups_of(tx: &Tx, repo: i64, owners: &Owners) -> Vec<Vec<String>> {
    let Some(repo) = tx.table::<Repos>().get(repo) else {
        return Vec::new();
    };
    owners.index.groups(
        owners.rules.as_deref(),
        &codeowners::RepoOwners { tx, repo },
        WALK_BYTES,
    )
}

impl OwnerIndex {
    fn of(rules: &Rules, paths: Vec<String>, limits: (usize, usize), room: &mut usize) -> Self {
        match Classes::of(rules, &paths, limits, room) {
            Some(Some(classes)) => Self::Classes(Arc::new(classes)),
            tried => Self::Paths(
                paths.into_iter().map(String::into_boxed_str).collect(),
                PartIndex(tried.map_or_else(OnceLock::new, |_| OnceLock::from(None))),
            ),
        }
    }

    fn closed(index: &Arc<Self>, rules: Option<&Rules>) -> Option<Arc<Self>> {
        match &**index {
            Self::Fixed(_) | Self::Classes(_) => Some(Arc::clone(index)),
            Self::Paths(..) => index
                .classes(rules, WALK_BYTES)
                .map(|classes| Arc::new(Self::Classes(Arc::clone(classes)))),
        }
    }

    fn groups(
        &self,
        rules: Option<&Rules>,
        who: &impl codeowners::Owners,
        budget: usize,
    ) -> Vec<Vec<String>> {
        match (self, self.classes(rules, budget), rules) {
            (Self::Fixed(groups), ..) => groups.to_vec(),
            (_, Some(classes), _) => classes.groups(who),
            (Self::Paths(paths, _), None, Some(rules)) => rules.groups(paths, who, budget),
            _ => Vec::new(),
        }
    }

    fn classes(&self, rules: Option<&Rules>, budget: usize) -> Option<&Arc<Classes>> {
        match self {
            Self::Fixed(_) => None,
            Self::Classes(classes) => Some(classes),
            Self::Paths(paths, parts) => parts
                .0
                .get_or_init(|| {
                    let rules = rules?;
                    let limits = (OWNER_INDEX_BYTES, budget);
                    rules
                        .whole()
                        .map_or_else(
                            || Classes::in_parts(rules, paths, limits),
                            |view| Classes::by(rules, view, paths, limits),
                        )
                        .map(Arc::new)
                })
                .as_ref(),
        }
    }
}

const UNSEEN: u32 = u32::MAX;

struct Partition {
    heads: Vec<u32>,
    place: Vec<u32>,
    class: Vec<u32>,
    runs: Vec<(u32, u32)>,
    parent: Vec<u32>,
    marks: Vec<u32>,
    touched: Vec<u32>,
}

impl Partition {
    fn new(heads: usize, spare: &mut usize) -> Option<Self> {
        *spare = spare.checked_sub(heads * size_of::<u32>())?;
        Some(Self {
            heads: Vec::new(),
            place: vec![UNSEEN; heads],
            class: Vec::new(),
            runs: Vec::new(),
            parent: Vec::new(),
            marks: Vec::new(),
            touched: Vec::new(),
        })
    }

    fn open(&mut self, run: (u32, u32), parent: u32, spare: &mut usize) -> Option<u32> {
        let id = narrow(self.runs.len());
        grow(&mut self.runs, 1, spare)?;
        grow(&mut self.parent, 1, spare)?;
        grow(&mut self.marks, 1, spare)?;
        self.runs.push(run);
        self.parent.push(parent);
        self.marks.push(0);
        Some(id)
    }

    fn refine(&mut self, covering: &[u32], out: &mut Vec<u32>, spare: &mut usize) -> Option<()> {
        out.clear();
        let fresh = narrow(self.heads.len());
        for &head in covering {
            let Some(spot) = self.place.get_mut(head as usize) else {
                continue;
            };
            let at = *spot;
            if at == UNSEEN {
                *spot = narrow(self.heads.len());
                grow(&mut self.heads, 1, spare)?;
                self.heads.push(head);
                continue;
            }
            let Some(&class) = self.class.get(at as usize) else {
                continue;
            };
            let (Some(&(start, _)), Some(mark)) = (
                self.runs.get(class as usize),
                self.marks.get_mut(class as usize),
            ) else {
                continue;
            };
            if *mark == 0 {
                grow(&mut self.touched, 1, spare)?;
                self.touched.push(class);
            }
            let to = start + *mark;
            *mark += 1;
            self.heads.swap(at as usize, to as usize);
            if let Some(&moved) = self.heads.get(at as usize)
                && let Some(spot) = self.place.get_mut(moved as usize)
            {
                *spot = at;
            }
            if let Some(spot) = self.place.get_mut(head as usize) {
                *spot = to;
            }
        }
        let end = narrow(self.heads.len());
        if end > fresh {
            let id = self.open((fresh, end), UNSEEN, spare)?;
            let more = end as usize - self.class.len();
            grow(&mut self.class, more, spare)?;
            self.class.resize(end as usize, id);
            grow(out, 1, spare)?;
            out.push(id);
        }
        let mut touched = std::mem::take(&mut self.touched);
        for &class in &touched {
            let (Some(mark), Some(&run)) = (
                self.marks.get_mut(class as usize).map(std::mem::take),
                self.runs.get(class as usize),
            ) else {
                continue;
            };
            grow(out, 1, spare)?;
            if run.0 + mark == run.1 {
                out.push(class);
                continue;
            }
            let split = (run.0, run.0 + mark);
            let id = self.open(split, class, spare)?;
            if let Some(run) = self.runs.get_mut(class as usize) {
                run.0 += mark;
            }
            for at in self
                .class
                .get_mut(split.0 as usize..split.1 as usize)
                .unwrap_or_default()
            {
                *at = id;
            }
            out.push(id);
        }
        touched.clear();
        self.touched = touched;
        Some(())
    }

    fn children(&self, spare: &mut usize) -> Option<(Vec<u32>, Vec<u32>)> {
        let kids = self.parent.iter().filter(|&&p| p != UNSEEN).count();
        *spare = spare.checked_sub((2 * self.runs.len() + kids) * size_of::<u32>())?;
        let mut ends = vec![0_u32; self.runs.len()];
        for &parent in &self.parent {
            if let Some(count) = ends.get_mut(parent as usize) {
                *count += 1;
            }
        }
        let mut next = Vec::with_capacity(ends.len());
        let mut total = 0;
        for end in &mut ends {
            next.push(total);
            total += *end;
            *end = total;
        }
        let mut kids = vec![0_u32; total as usize];
        for (id, &parent) in (0_u32..).zip(&self.parent) {
            if let Some(at) = next.get_mut(parent as usize)
                && let Some(kid) = kids.get_mut(*at as usize)
            {
                *kid = id;
                *at += 1;
            }
        }
        free(next, spare);
        Some((kids, ends))
    }

    fn finish(
        &mut self,
        records: (&[u32], &[u32]),
        times: &[u32],
        spare: &mut usize,
    ) -> Option<(Vec<u32>, Vec<u32>)> {
        for list in [
            &mut self.place,
            &mut self.class,
            &mut self.marks,
            &mut self.touched,
        ] {
            free(std::mem::take(list), spare);
        }
        let (kids, kid_ends) = self.children(spare)?;
        free(std::mem::take(&mut self.parent), spare);
        *spare = spare.checked_sub(size_of_val(times))?;
        let (mut finals, mut final_ends) = (Vec::new(), Vec::with_capacity(times.len()));
        let mut stack = Vec::new();
        for (i, &time) in times.iter().enumerate() {
            for &class in run(records.0, records.1, i) {
                grow(&mut finals, 1, spare)?;
                finals.push(class);
                let all = run(&kids, &kid_ends, class as usize);
                let later = all.get(all.partition_point(|&kid| kid < time)..);
                let later = later.unwrap_or_default();
                grow(&mut stack, later.len(), spare)?;
                stack.extend_from_slice(later);
            }
            while let Some(class) = stack.pop() {
                grow(&mut finals, 1, spare)?;
                finals.push(class);
                let kids = run(&kids, &kid_ends, class as usize);
                grow(&mut stack, kids.len(), spare)?;
                stack.extend_from_slice(kids);
            }
            final_ends.push(narrow(finals.len()));
        }
        free(kids, spare);
        free(kid_ends, spare);
        free(stack, spare);
        Some((finals, final_ends))
    }

    fn class(&self, class: usize) -> &[u32] {
        self.runs.get(class).map_or(&[], |&(start, end)| {
            self.heads
                .get(start as usize..end as usize)
                .unwrap_or_default()
        })
    }
}

#[derive(PartialEq, Eq)]
struct Classes {
    owners: Box<[Box<[Box<str>]>]>,
    chains: Box<[(u32, u32)]>,
    chain_ends: Box<[u32]>,
    lists: Box<[u32]>,
    list_ends: Box<[u32]>,
}

type Chains = (Box<[Box<[Box<str>]>]>, Box<[(u32, u32)]>, Box<[u32]>);

fn chains_of<I: Iterator<Item = usize> + Clone>(
    rules: &Rules,
    (classes, copies_of): (usize, impl Fn(usize) -> I),
    (bytes, limit): (usize, usize),
) -> Option<Chains> {
    let room = limit.checked_sub(bytes + classes * size_of::<u32>())?;
    let mut chain_ends = Vec::with_capacity(classes);
    let (mut interned, mut copies) = (Interned::default(), Vec::new());
    let mut kept = 0;
    for class in 0..classes {
        let all = copies_of(class);
        let count = all.clone().count();
        copies.clear();
        room.checked_sub(interned.bytes() + list_bytes(&copies) + vec_growth(&copies, count))?;
        copies.reserve(count);
        copies.extend(all);
        let held = (&mut interned, &mut copies);
        kept_chains(rules, held, (narrow(class + 1), room), |_, _| {
            kept += 1;
            true
        })?;
        chain_ends.push(narrow(kept));
    }
    let room = room.checked_sub(kept * size_of::<(u32, u32)>())?;
    room.checked_sub(interned.bytes() + list_bytes(&copies))?;
    let mut chains = Vec::with_capacity(kept);
    interned.stamps.fill(0);
    for (class, &end) in chain_ends.iter().enumerate() {
        if chains.len() == end as usize {
            continue;
        }
        copies.clear();
        copies.extend(copies_of(class));
        let held = (&mut interned, &mut copies);
        kept_chains(rules, held, (narrow(class + 1), room), |i, id| {
            chains.push((narrow(i), id));
            chains.len() < end as usize
        })?;
    }
    drop(copies);
    let Interned {
        owners,
        names,
        heads,
        earlier,
        stamps,
    } = interned;
    drop((heads, earlier, stamps));
    room.checked_sub(names + list_bytes(&owners) + shrink_bytes(&owners))?;
    Some((owners.into(), chains.into(), chain_ends.into()))
}

fn kept_chains(
    rules: &Rules,
    (interned, copies): (&mut Interned, &mut Vec<usize>),
    (stamp, room): (u32, usize),
    mut keep: impl FnMut(usize, u32) -> bool,
) -> Option<()> {
    copies.sort_unstable_by(|a, b| b.cmp(a));
    let room = room.checked_sub(list_bytes(copies))?;
    for &i in copies.iter() {
        let Some(names) = rules.owners(i) else {
            continue;
        };
        let always = names.clone().next().is_none();
        let id = interned.id(names, room)?;
        if interned.stamps.get(id as usize) == Some(&stamp) {
            continue;
        }
        if let Some(at) = interned.stamps.get_mut(id as usize) {
            *at = stamp;
        }
        if !keep(i, id) || always {
            break;
        }
    }
    Some(())
}

#[derive(Default)]
struct Interned {
    heads: HashMap<u64, u32, FixedState>,
    earlier: Vec<u32>,
    owners: Vec<Box<[Box<str>]>>,
    stamps: Vec<u32>,
    names: usize,
}

impl Interned {
    fn bytes(&self) -> usize {
        self.names
            + table_bytes(&self.heads)
            + list_bytes(&self.earlier)
            + list_bytes(&self.owners)
            + list_bytes(&self.stamps)
    }

    fn id<'n>(&mut self, names: impl Iterator<Item = &'n str> + Clone, room: usize) -> Option<u32> {
        let mut hasher = self.heads.hasher().build_hasher();
        let mut count = 0;
        for name in names.clone() {
            name.hash(&mut hasher);
            count += 1;
        }
        let hash = hasher.finish();
        let mut at = self.heads.get(&hash).copied().unwrap_or(NONE);
        while let Some(list) = self.owners.get(at as usize) {
            if list.len() == count && list.iter().map(|name| &**name).eq(names.clone()) {
                return Some(at);
            }
            at = self.earlier.get(at as usize).copied().unwrap_or(NONE);
        }
        let copy = count * size_of::<Box<str>>() + names.clone().map(str::len).sum::<usize>();
        let held = held_after(
            self.bytes(),
            &[
                (vec_growth(&self.owners, 1), list_bytes(&self.owners)),
                (vec_growth(&self.earlier, 1), list_bytes(&self.earlier)),
                (vec_growth(&self.stamps, 1), list_bytes(&self.stamps)),
                (map_growth(&self.heads, 1), table_bytes(&self.heads)),
            ],
            room,
        )?;
        room.checked_sub(held + copy)?;
        self.owners.reserve(1);
        self.earlier.reserve(1);
        self.stamps.reserve(1);
        self.heads.reserve(1);
        let id = narrow(self.owners.len());
        let mut list = Vec::with_capacity(count);
        list.extend(names.map(Box::<str>::from));
        self.owners.push(list.into_boxed_slice());
        self.earlier
            .push(self.heads.insert(hash, id).unwrap_or(NONE));
        self.stamps.push(0);
        self.names += copy;
        Some(id)
    }
}

fn held_after(mut held: usize, growths: &[(usize, usize)], room: usize) -> Option<usize> {
    for &(growth, old) in growths {
        room.checked_sub(held + growth)?;
        if growth > 0 {
            held = held + growth - old;
        }
    }
    Some(held)
}

fn run<'i, T>(items: &'i [T], ends: &[u32], i: usize) -> &'i [T] {
    let start = i
        .checked_sub(1)
        .and_then(|before| ends.get(before))
        .map_or(0, |&end| end as usize);
    let end = ends.get(i).map_or(start, |&end| end as usize);
    items.get(start..end).unwrap_or_default()
}

impl Classes {
    #[expect(
        clippy::option_option,
        reason = "as in `PartIndex`, none is an index not tried, and some none one past its limit"
    )]
    fn of(
        rules: &Rules,
        paths: &[String],
        limits: (usize, usize),
        room: &mut usize,
    ) -> Option<Option<Self>> {
        let Some(found) = rules.reachable(paths, room) else {
            return Some(Self::by(rules, rules.whole.get()?.as_ref()?, paths, limits));
        };
        if found.len().saturating_mul(paths.len()) <= DIRECT
            && let Some(classes) = Self::direct(rules, &found, paths, limits.0)
        {
            return Some(Some(classes));
        }
        Some(Self::by(rules, &View::of(rules, &found)?, paths, limits))
    }

    fn in_parts(
        rules: &Rules,
        paths: &[impl AsRef<str>],
        (limit, budget): (usize, usize),
    ) -> Option<Self> {
        limit.checked_sub(paths.len() * size_of::<u32>())?;
        let mut merged = Merged::new(paths.len());
        rules.each_part(|part| {
            let room = limit.checked_sub(merged.bytes())?;
            let (classes, of_files) = match part {
                Part::View(view) => Self::by_files(rules, view, paths, (room, budget))?,
                Part::Rule(i) => Self::direct_files(rules, &[i], paths, room)?,
            };
            merged.add(classes, &of_files, limit)
        })?;
        merged.into_classes(limit)
    }

    fn direct(rules: &Rules, found: &[u32], paths: &[String], limit: usize) -> Option<Self> {
        Self::direct_files(rules, found, paths, limit).map(|(classes, _)| classes)
    }

    fn direct_files(
        rules: &Rules,
        found: &[u32],
        paths: &[impl AsRef<str>],
        limit: usize,
    ) -> Option<(Self, Vec<u32>)> {
        let mut bytes =
            paths.len() * (size_of::<Vec<u32>>() + size_of::<u32>()) + size_of_val(found);
        if bytes > limit {
            return None;
        }
        let mut sets = Vec::<Vec<u32>>::with_capacity(paths.len());
        let mut of_files = Vec::with_capacity(paths.len());
        let mut covering = Vec::with_capacity(found.len());
        for path in paths {
            let path = path.as_ref();
            covering.clear();
            for &i in found.iter().rev() {
                if codeowners::covers_within(rules.pattern(i), path, limit.checked_sub(bytes)?)? {
                    covering.push(i);
                }
            }
            if covering.is_empty() {
                of_files.push(NONE);
                continue;
            }
            if let Some(at) = sets.iter().position(|set| *set == covering) {
                of_files.push(narrow(at));
                continue;
            }
            of_files.push(narrow(sets.len()));
            bytes += size_of_val(covering.as_slice());
            if bytes > limit {
                return None;
            }
            sets.push(covering.clone());
        }
        drop(covering);
        bytes -= size_of_val(found);
        bytes += 2 * sets.len() * size_of::<u32>();
        if bytes > limit {
            return None;
        }
        let lists = (0..sets.len()).map(narrow).collect();
        let list_ends = (1..=sets.len()).map(narrow).collect();
        let sets = &sets;
        let copies_of = move |class: usize| {
            sets.get(class)
                .map_or(&[][..], Vec::as_slice)
                .iter()
                .map(|&i| i as usize)
        };
        let (owners, chains, chain_ends) =
            chains_of(rules, (sets.len(), copies_of), (bytes, limit))?;
        let classes = Self {
            owners,
            chains,
            chain_ends,
            lists,
            list_ends,
        };
        Some((classes, of_files))
    }

    fn by(
        rules: &Rules,
        view: &View,
        paths: &[impl AsRef<str>],
        limits: (usize, usize),
    ) -> Option<Self> {
        Self::by_files(rules, view, paths, limits).map(|(classes, _)| classes)
    }

    fn by_files(
        rules: &Rules,
        view: &View,
        paths: &[impl AsRef<str>],
        (limit, budget): (usize, usize),
    ) -> Option<(Self, Vec<u32>)> {
        let walk = view.matcher.walk(&rules.text, paths, budget).ok()?;
        let mut spare = limit.checked_sub(walk.groups.len() * size_of::<u32>())?;
        let mut slot = vec![NONE; walk.groups.len()];
        let mut parts = Partition::new(view.heads.len(), &mut spare)?;
        let (mut records, mut record_ends, mut times, mut list) =
            (Vec::new(), Vec::new(), Vec::new(), Vec::new());
        let mut sets = HashMap::default();
        for &group in &walk.hits {
            let Some(at) = slot.get_mut(group as usize).filter(|at| **at == NONE) else {
                continue;
            };
            *at = narrow(times.len());
            walk.fill(group, &mut sets, &mut spare)?;
            parts.refine(walk.members(group, &sets), &mut list, &mut spare)?;
            grow(&mut records, list.len(), &mut spare)?;
            grow(&mut record_ends, 1, &mut spare)?;
            grow(&mut times, 1, &mut spare)?;
            records.extend_from_slice(&list);
            record_ends.push(narrow(records.len()));
            times.push(narrow(parts.runs.len()));
        }
        spare += table_bytes(&sets) + sets.values().map(|set| size_of_val(&**set)).sum::<usize>();
        drop(sets);
        free(list, &mut spare);
        let (finals, final_ends) = parts.finish((&records, &record_ends), &times, &mut spare)?;
        free(records, &mut spare);
        free(record_ends, &mut spare);
        free(times, &mut spare);
        let (items, item_ends, mut of_files) = walk.lists(
            |group| {
                slot.get(group as usize)
                    .map_or(&[][..], |&i| run(&finals, &final_ends, i as usize))
            },
            &mut spare,
        )?;
        drop(walk);
        for list in [finals, final_ends, slot] {
            free(list, &mut spare);
        }
        let mut known: HashMap<u32, u32, FixedState> = HashMap::default();
        let mut total = 0;
        for &list in &of_files {
            if list == NONE || known.contains_key(&list) {
                continue;
            }
            total += run(&items, &item_ends, list as usize).len();
            spare.checked_sub((total + known.len() + 1) * size_of::<u32>())?;
            let at = narrow(known.len());
            put(&mut known, (list, at), &mut spare)?;
        }
        spare = spare.checked_sub((total + known.len()) * size_of::<u32>())?;
        let (mut lists, mut list_ends) =
            (Vec::with_capacity(total), Vec::with_capacity(known.len()));
        for list in &mut of_files {
            let Some(&at) = known.get(list) else {
                *list = NONE;
                continue;
            };
            if at as usize == list_ends.len() {
                lists.extend_from_slice(run(&items, &item_ends, *list as usize));
                list_ends.push(narrow(lists.len()));
            }
            *list = at;
        }
        spare += table_bytes(&known);
        drop(known);
        free(items, &mut spare);
        free(item_ends, &mut spare);
        let bytes = limit.checked_sub(spare)?;
        let parts = &parts;
        let copies_of = move |class: usize| {
            parts
                .class(class)
                .iter()
                .flat_map(move |&id| view.copies_of(id))
                .map(|&i| i as usize)
        };
        let (owners, chains, chain_ends) =
            chains_of(rules, (parts.runs.len(), copies_of), (bytes, limit))?;
        let classes = Self {
            owners,
            chains,
            chain_ends,
            lists: lists.into(),
            list_ends: list_ends.into(),
        };
        Some((classes, of_files))
    }

    fn bytes(&self) -> usize {
        self.owners
            .iter()
            .map(|names| names_bytes(names))
            .sum::<usize>()
            + size_of_val(&*self.chains)
            + size_of_val(&*self.chain_ends)
            + size_of_val(&*self.lists)
            + size_of_val(&*self.list_ends)
    }

    fn groups(&self, who: &impl codeowners::Owners) -> Vec<Vec<String>> {
        let mut valid: Vec<Option<bool>> = vec![None; self.owners.len()];
        let mut answers: Vec<Option<Option<(u32, u32)>>> = vec![None; self.chain_ends.len()];
        let mut seen = vec![false; self.owners.len()];
        let mut groups = Vec::new();
        for i in 0..self.list_ends.len() {
            let best = run(&self.lists, &self.list_ends, i)
                .iter()
                .filter_map(|&class| {
                    *answers.get_mut(class as usize)?.get_or_insert_with(|| {
                        run(&self.chains, &self.chain_ends, class as usize)
                            .iter()
                            .copied()
                            .find(|&(_, id)| {
                                valid.get_mut(id as usize).is_some_and(|known| {
                                    *known.get_or_insert_with(|| {
                                        self.owners.get(id as usize).is_some_and(|names| {
                                            codeowners::can_all_write(
                                                names.iter().map(|name| &**name),
                                                who,
                                            )
                                        })
                                    })
                                })
                            })
                    })
                })
                .max();
            let Some((_, id)) = best else {
                continue;
            };
            let (Some(shown), Some(names)) =
                (seen.get_mut(id as usize), self.owners.get(id as usize))
            else {
                continue;
            };
            if !*shown && !names.is_empty() {
                *shown = true;
                groups.push(names.iter().map(ToString::to_string).collect());
            }
        }
        groups
    }
}

struct Merged {
    owners: HashMap<Box<[Box<str>]>, u32, FixedState>,
    names: usize,
    chains: Vec<(u32, u32)>,
    chain_ends: Vec<u32>,
    lists: Vec<u32>,
    list_ends: Vec<u32>,
    joins: Vec<(u32, u32, u32)>,
    joined: HashMap<(u32, u32), u32, FixedState>,
    files: Vec<u32>,
    parts: usize,
}

impl Merged {
    fn new(files: usize) -> Self {
        Self {
            owners: HashMap::default(),
            names: 0,
            chains: Vec::new(),
            chain_ends: Vec::new(),
            lists: Vec::new(),
            list_ends: Vec::new(),
            joins: Vec::new(),
            joined: HashMap::default(),
            files: vec![NONE; files],
            parts: 0,
        }
    }

    fn bytes(&self) -> usize {
        self.names
            + table_bytes(&self.owners)
            + list_bytes(&self.chains)
            + list_bytes(&self.chain_ends)
            + list_bytes(&self.lists)
            + list_bytes(&self.list_ends)
            + list_bytes(&self.joins)
            + table_bytes(&self.joined)
            + list_bytes(&self.files)
    }

    fn add(&mut self, classes: Classes, of_files: &[u32], limit: usize) -> Option<()> {
        self.joined.clear();
        let part_bytes = classes.bytes() + size_of_val(of_files);
        let ids_bytes = classes.owners.len() * size_of::<u32>();
        let new = if self.owners.len() + classes.owners.len() <= self.owners.capacity() {
            0
        } else {
            classes
                .owners
                .iter()
                .filter(|names| !self.owners.contains_key(*names))
                .count()
        };
        let (chains, chain_ends) = (classes.chains.len(), classes.chain_ends.len());
        let (lists, list_ends) = (classes.lists.len(), classes.list_ends.len());
        let held = held_after(
            self.bytes() + part_bytes,
            &[
                (vec_growth(&self.chains, chains), list_bytes(&self.chains)),
                (
                    vec_growth(&self.chain_ends, chain_ends),
                    list_bytes(&self.chain_ends),
                ),
                (vec_growth(&self.lists, lists), list_bytes(&self.lists)),
                (
                    vec_growth(&self.list_ends, list_ends),
                    list_bytes(&self.list_ends),
                ),
                (table_growth(&self.owners, new), table_bytes(&self.owners)),
            ],
            limit,
        )?;
        limit.checked_sub(held + ids_bytes)?;
        self.chains.reserve(chains);
        self.chain_ends.reserve(chain_ends);
        self.lists.reserve(lists);
        self.list_ends.reserve(list_ends);
        self.owners.reserve(new);
        self.parts += 1;
        let offset = narrow(self.chain_ends.len());
        let ids: Vec<u32> = classes
            .owners
            .into_vec()
            .into_iter()
            .map(|names| {
                let next = narrow(self.owners.len());
                *self.owners.entry(names).or_insert_with_key(|names| {
                    self.names += names_heap_bytes(names);
                    next
                })
            })
            .collect();
        for class in 0..classes.chain_ends.len() {
            for &(i, id) in run(&classes.chains, &classes.chain_ends, class) {
                let id = ids.get(id as usize).copied().unwrap_or(NONE);
                self.chains.push((i, id));
            }
            self.chain_ends.push(narrow(self.chains.len()));
        }
        let (first, at) = (narrow(self.list_ends.len()), narrow(self.lists.len()));
        self.lists
            .extend(classes.lists.iter().map(|&class| class + offset));
        self.list_ends
            .extend(classes.list_ends.iter().map(|&end| end + at));
        drop((
            ids,
            classes.chains,
            classes.chain_ends,
            classes.lists,
            classes.list_ends,
        ));
        self.join(first, of_files, limit)
    }

    fn join(&mut self, first: u32, of_files: &[u32], limit: usize) -> Option<()> {
        let rest = self.bytes() - list_bytes(&self.joins) - table_bytes(&self.joined)
            + size_of_val(of_files);
        let Self {
            lists,
            list_ends,
            joins,
            joined,
            files,
            ..
        } = self;
        for (file, &list) in files.iter_mut().zip(of_files) {
            if list == NONE {
                continue;
            }
            let (earlier, part) = (*file, first + list);
            if let Some(&join) = joined.get(&(earlier, part)) {
                *file = join;
                continue;
            }
            held_after(
                rest + list_bytes(joins) + table_bytes(joined),
                &[
                    (map_growth(joined, 1), table_bytes(joined)),
                    (vec_growth(joins, 1), list_bytes(joins)),
                ],
                limit,
            )?;
            let length = joins.get(earlier as usize).map_or(0, |join| join.2)
                + narrow(run(lists, list_ends, part as usize).len());
            *file = narrow(joins.len());
            joined.insert((earlier, part), *file);
            joins.push((earlier, part, length));
        }
        Some(())
    }

    fn into_classes(self, limit: usize) -> Option<Classes> {
        let mut spare = limit.checked_sub(self.bytes())?;
        let Self {
            owners: table,
            chains,
            chain_ends,
            lists: sources,
            list_ends: source_ends,
            joins,
            joined,
            files,
            parts: part_count,
            ..
        } = self;
        spare += table_bytes(&joined);
        drop(joined);
        spare = spare.checked_sub(joins.len())?;
        let mut seen = vec![false; joins.len()];
        let (mut count, mut total) = (0, 0);
        for &join in &files {
            if let Some(shown) = seen.get_mut(join as usize)
                && !*shown
            {
                *shown = true;
                count += 1;
                total += joins.get(join as usize).map_or(0, |join| join.2 as usize);
            }
        }
        spare = spare.checked_sub((total + count + part_count) * size_of::<u32>())?;
        seen.fill(false);
        let (mut lists, mut list_ends) = (Vec::with_capacity(total), Vec::with_capacity(count));
        let mut parts = Vec::with_capacity(part_count);
        for &join in &files {
            let Some(shown) = seen.get_mut(join as usize).filter(|shown| !**shown) else {
                continue;
            };
            *shown = true;
            parts.clear();
            let mut next = join;
            while let Some(&(earlier, part, _)) = joins.get(next as usize) {
                parts.push(part);
                next = earlier;
            }
            for &part in parts.iter().rev() {
                lists.extend_from_slice(run(&sources, &source_ends, part as usize));
            }
            list_ends.push(narrow(lists.len()));
        }
        free(parts, &mut spare);
        free(seen, &mut spare);
        free(files, &mut spare);
        free(joins, &mut spare);
        free(sources, &mut spare);
        free(source_ends, &mut spare);
        spare = spare.checked_sub(table.len() * size_of::<Box<[Box<str>]>>())?;
        let mut owners: Vec<Box<[Box<str>]>> = vec![Box::default(); table.len()];
        let held = table_bytes(&table);
        for (names, id) in table {
            if let Some(at) = owners.get_mut(id as usize) {
                *at = names;
            }
        }
        spare += held;
        Some(Classes {
            owners: boxed(owners, &mut spare)?,
            chains: boxed(chains, &mut spare)?,
            chain_ends: boxed(chain_ends, &mut spare)?,
            lists: boxed(lists, &mut spare)?,
            list_ends: boxed(list_ends, &mut spare)?,
        })
    }
}

fn names_bytes(names: &[Box<str>]) -> usize {
    size_of::<Box<[Box<str>]>>() + names_heap_bytes(names)
}

fn names_heap_bytes(names: &[Box<str>]) -> usize {
    names
        .iter()
        .map(|name| name.len() + size_of::<Box<str>>())
        .sum()
}

impl Entity for MergeFacts {
    fn id(&self) -> i64 {
        self.issue_id
    }
    fn repo_id(&self) -> Option<i64> {
        Some(self.repo_id)
    }
    fn references(&self) -> Vec<i64> {
        self.owners.parsed().map(blob_key).into_iter().collect()
    }
    fn same_references(&self, old: &Self) -> bool {
        self.owners.parsed() == old.owners.parsed()
    }
}

/// GitHub's `mergeable_state` of a pull request. An open one answers from its last test merge
/// and the base branch's rulesets, reviews and checks as they are now: `unknown` while
/// `mergeable` is `null`, `dirty` on a conflict, `behind` when a strict status check rule
/// needs the base tip in the head, `blocked` while a required check, a required approval or a
/// required thread resolution is missing, `unstable` while another check or status does not
/// pass, and `clean` otherwise. A required check reads the test merge commit when that commit
/// merges the head into the base or an older base and has a result for it, and the head
/// otherwise, as a merge does, and a check run and a commit status of one name
/// must both pass. A draft answers as a ready one. A closed one keeps the state it had when it
/// closed.
#[must_use]
pub fn mergeable_state(tx: &Tx, issue: &Issue) -> &'static str {
    let Some(p) = issue.pull.as_ref() else {
        return "unknown";
    };
    let facts = tx.table::<MergeStates>().get(issue.id);
    match issue.state {
        IssueState::Closed => facts
            .and_then(|f| f.closed)
            .unwrap_or_else(|| open_state(tx, issue, p, (false, None))),
        IssueState::Open => open_state(
            tx,
            issue,
            p,
            facts.map_or((false, None), |f| (f.behind, f.test_merge)),
        ),
    }
}

/// What a push that moves the base of many pull requests reads once for all of them: the
/// CODEOWNERS blob of the last base tip, the rules of the last blob read, each ancestry
/// answer, and the commits that a forward push adds.
#[derive(Default)]
pub(crate) struct PushMemo {
    at: Option<(i64, ObjectId)>,
    blob: Option<ObjectId>,
    rules: Option<(ObjectId, Arc<Rules>)>,
    room: usize,
    histories: HashMap<(i64, ObjectId), Ancestry>,
    push: Option<BasePush>,
}

struct Rule {
    number: u32,
    raw: Range<u32>,
    pattern: Range<u32>,
}

struct Rules {
    text: String,
    all: Vec<Rule>,
    reach: Reach,
    budget: usize,
    limit: usize,
    whole: OnceLock<Option<View>>,
    parts: OnceLock<Parts>,
}

type Parts = Box<[(Range<u32>, bool)]>;

enum Part<'v> {
    View(&'v View),
    Rule(u32),
}

struct Reach {
    first: HashMap<u64, u32, FixedState>,
    next: Vec<u32>,
    loose: Vec<u32>,
}

struct View {
    matcher: Matcher,
    heads: Vec<u32>,
    copies: Vec<u32>,
    copy_ends: Vec<u32>,
}

impl View {
    fn of(rules: &Rules, found: &Vec<u32>) -> Option<Self> {
        let mut spare = rules
            .limit
            .checked_sub(list_bytes(found) + size_of_val(found.as_slice()))?;
        let mut head_of: HashMap<&str, u32, FixedState> = HashMap::default();
        let (mut heads, mut counts) = (Vec::new(), Vec::new());
        let mut ids = Vec::with_capacity(found.len());
        for &i in found {
            let pattern = rules.pattern(i);
            let id = if let Some(&id) = head_of.get(pattern) {
                id
            } else {
                reserve_table_within(&mut head_of, 1, (&mut spare, 0))?;
                grow(&mut heads, 1, &mut spare)?;
                grow(&mut counts, 1, &mut spare)?;
                heads.push(i);
                counts.push(0_u32);
                let id = narrow(heads.len() - 1);
                head_of.insert(pattern, id);
                id
            };
            if let Some(count) = counts.get_mut(id as usize) {
                *count += 1;
            }
            ids.push(id);
        }
        spare += table_bytes(&head_of);
        drop(head_of);
        spare = spare.checked_sub(size_of_val(counts.as_slice()))?;
        let mut cursor = Vec::with_capacity(counts.len());
        let mut total = 0;
        for &count in &counts {
            cursor.push(total);
            total += count;
        }
        free(counts, &mut spare);
        spare = spare.checked_sub(total as usize * size_of::<u32>())?;
        let mut copies = vec![NONE; total as usize];
        for (&i, &id) in found.iter().zip(&ids).rev() {
            if let Some(at) = cursor.get_mut(id as usize) {
                if let Some(copy) = copies.get_mut(*at as usize) {
                    *copy = i;
                }
                *at += 1;
            }
        }
        free(ids, &mut spare);
        spare =
            spare.checked_sub(size_of_val(copies.as_slice()) + size_of_val(cursor.as_slice()))?;
        let mut kept = Vec::with_capacity(copies.len());
        let mut copy_ends = Vec::with_capacity(cursor.len());
        let mut seen: HashSet<&str, FixedState> = HashSet::default();
        let mut from = 0;
        for &end in &cursor {
            let run = copies.get(from as usize..end as usize).unwrap_or_default();
            from = end;
            if let [one] = run {
                kept.push(*one);
            } else {
                seen.clear();
                for &i in run {
                    let raw = rules.raw(i);
                    if seen.contains(raw) {
                        continue;
                    }
                    let old = set_bytes(&seen);
                    spare.checked_sub(set_growth(&seen, 1))?;
                    seen.reserve(1);
                    spare = (spare + old).checked_sub(set_bytes(&seen))?;
                    seen.insert(raw);
                    kept.push(i);
                }
            }
            copy_ends.push(narrow(kept.len()));
        }
        spare += set_bytes(&seen);
        drop(seen);
        free(copies, &mut spare);
        free(cursor, &mut spare);
        let matcher = Matcher::of(&rules.text, &rules.all, &heads, (rules.budget, spare))?;
        Some(Self {
            matcher,
            heads,
            copies: kept,
            copy_ends,
        })
    }

    fn copies_of(&self, id: u32) -> &[u32] {
        run(&self.copies, &self.copy_ends, id as usize)
    }
}

impl PartialEq for Rules {
    fn eq(&self, other: &Self) -> bool {
        self.text == other.text
    }
}

impl Eq for Rules {}

impl Rules {
    fn of(text: String, (budget, copy_lines, limit): (usize, usize, usize)) -> Self {
        let lines = memchr::memchr_iter(b'\n', text.as_bytes()).count() + 1;
        let kept = (lines > copy_lines).then(|| newest_copies(&text));
        let rules = kept
            .as_ref()
            .map_or(lines, |kept| kept.iter().filter(|&&keep| keep).count());
        let mut all: Vec<Rule> = Vec::with_capacity(rules);
        let mut reach = Reach {
            first: HashMap::with_capacity_and_hasher(rules, FixedState::default()),
            next: Vec::with_capacity(rules),
            loose: Vec::new(),
        };
        let mut wild = memchr::memchr2_iter(b'*', b'?', text.as_bytes()).peekable();
        let spans = codeowners::spans(&text)
            .enumerate()
            .filter(|(i, _)| kept.as_ref().is_none_or(|kept| kept.get(*i) == Some(&true)))
            .map(|(_, span)| span);
        for (number, raw, pattern) in spans {
            let i = narrow(all.len());
            while wild.next_if(|&at| at < pattern.start).is_some() {}
            let plain = wild.peek().is_none_or(|&at| at >= pattern.end);
            let key = reach_of(text.get(pattern.clone()).unwrap_or_default(), plain);
            let next = key.and_then(|key| reach.first.insert(key, i));
            reach.next.push(next.unwrap_or(NONE));
            if key.is_none() {
                reach.loose.push(i);
            }
            all.push(Rule {
                number: narrow(number),
                raw: narrow(raw.start)..narrow(raw.end),
                pattern: narrow(pattern.start)..narrow(pattern.end),
            });
        }
        Self {
            text,
            all,
            reach,
            budget,
            limit,
            whole: OnceLock::new(),
            parts: OnceLock::new(),
        }
    }

    fn whole(&self) -> Option<&View> {
        self.whole
            .get_or_init(|| {
                let all: Vec<u32> = (0..narrow(self.all.len())).collect();
                View::of(self, &all)
            })
            .as_ref()
    }

    fn each_part(&self, mut visit: impl FnMut(Part<'_>) -> Option<()>) -> Option<()> {
        if let Some(parts) = self.parts.get() {
            for (range, fits) in parts {
                if *fits {
                    let found: Vec<u32> = range.clone().collect();
                    visit(Part::View(&View::of(self, &found)?))?;
                } else {
                    visit(Part::Rule(range.start))?;
                }
            }
            return Some(());
        }
        let all = narrow(self.all.len());
        let (mut ranges, mut parts) = (vec![all / 2..all, 0..all / 2], Vec::new());
        while let Some(range) = ranges.pop() {
            if range.is_empty() {
                continue;
            }
            let found: Vec<u32> = range.clone().collect();
            if let Some(view) = View::of(self, &found) {
                visit(Part::View(&view))?;
                parts.push((range, true));
            } else if found.len() > 1 {
                let middle = range.start + narrow(found.len() / 2);
                ranges.extend([middle..range.end, range.start..middle]);
            } else {
                visit(Part::Rule(range.start))?;
                parts.push((range, false));
            }
        }
        let _ = self.parts.set(parts.into());
        Some(())
    }

    fn pattern(&self, i: u32) -> &str {
        let rule = self.all.get(i as usize);
        rule.and_then(|rule| self.text.get(wide(&rule.pattern)))
            .unwrap_or_default()
    }

    fn raw(&self, i: u32) -> &str {
        let rule = self.all.get(i as usize);
        rule.and_then(|rule| self.text.get(wide(&rule.raw)))
            .unwrap_or_default()
    }

    fn reachable(&self, paths: &[impl AsRef<str>], room: &mut usize) -> Option<Vec<u32>> {
        if matches!(self.whole.get(), Some(Some(_))) || self.reach.loose.len() > *room {
            return None;
        }
        let mut keys = Vec::new();
        for path in paths {
            let path = path.as_ref();
            let mut end = 0;
            for segment in path.split('/') {
                end += segment.len();
                keys.push(reach_key(ROOT, path.as_bytes().get(..end)?));
                keys.push(reach_key(NAME, segment.as_bytes()));
                end += 1;
            }
            if keys.len() > room.saturating_mul(4) {
                keys.sort_unstable();
                keys.dedup();
                if keys.len() > room.saturating_mul(2) {
                    return None;
                }
            }
        }
        keys.sort_unstable();
        keys.dedup();
        if keys.len() > room.saturating_mul(2) {
            return None;
        }
        let mut found = self.reach.loose.clone();
        for key in keys {
            let mut at = self.reach.first.get(&key).copied();
            while let Some(i) = at {
                found.push(i);
                if found.len() > *room {
                    return None;
                }
                at = self
                    .reach
                    .next
                    .get(i as usize)
                    .copied()
                    .filter(|&n| n != NONE);
            }
        }
        *room -= found.len();
        found.sort_unstable();
        Some(found)
    }

    fn owners(&self, i: usize) -> Option<impl Iterator<Item = &str> + Clone> {
        codeowners::valid_owners(self.text.get(wide(&self.all.get(i)?.raw))?)
    }

    fn line(&self, i: usize) -> Option<codeowners::Line<'_>> {
        let rule = self.all.get(i)?;
        let line = codeowners::lines(self.text.get(wide(&rule.raw))?).next()?;
        Some(codeowners::Line {
            number: rule.number as usize,
            ..line
        })
    }

    fn last_valid(&self, copies: &[u32], who: &impl codeowners::Owners) -> Option<usize> {
        copies
            .iter()
            .map(|&i| i as usize)
            .find(|&i| self.line(i).is_some_and(|line| line.is_valid(who)))
    }

    fn groups(
        &self,
        paths: &[Box<str>],
        who: &impl codeowners::Owners,
        budget: usize,
    ) -> Vec<Vec<String>> {
        let mut lines = vec![None; paths.len()];
        match self.whole() {
            Some(whole) => self.best_by(whole, paths, (who, budget), &mut lines),
            None => self.best_in_parts(paths, (who, budget), &mut lines),
        }
        let mut chosen: HashSet<usize, FixedState> = HashSet::default();
        let mut seen: HashSet<Vec<String>, FixedState> = HashSet::default();
        let mut groups: Vec<Vec<String>> = Vec::new();
        for line in lines {
            let Some(line) = line
                .filter(|&i| chosen.insert(i))
                .and_then(|i| self.line(i))
            else {
                continue;
            };
            let group: Vec<String> = line.owners.iter().map(|(_, o)| (*o).to_owned()).collect();
            if !group.is_empty() && seen.insert(group.clone()) {
                groups.push(group);
            }
        }
        groups
    }

    fn best_by(
        &self,
        view: &View,
        paths: &[Box<str>],
        (who, budget): (&impl codeowners::Owners, usize),
        lines: &mut [Option<usize>],
    ) {
        let mut valid: HashMap<u32, Option<usize>, FixedState> = HashMap::default();
        let mut found = Vec::with_capacity(paths.len());
        let mut parts = vec![paths];
        while let Some(part) = parts.pop() {
            let budget = if part.len() > 1 { budget } else { usize::MAX };
            if let Ok(walk) = view.matcher.walk(&self.text, part, budget) {
                self.best_lines((view, &walk), who, &mut valid, &mut found);
            } else {
                let (left, right) = part.split_at(part.len() / 2);
                parts.extend([right, left]);
            }
        }
        for (line, best) in lines.iter_mut().zip(found) {
            *line = (*line).max(best);
        }
    }

    fn best_in_parts(
        &self,
        paths: &[Box<str>],
        (who, budget): (&impl codeowners::Owners, usize),
        lines: &mut [Option<usize>],
    ) {
        self.each_part(|part| {
            match part {
                Part::View(view) => self.best_by(view, paths, (who, budget), lines),
                Part::Rule(i) => {
                    let Some(line) = self.last_valid(&[i], who) else {
                        return Some(());
                    };
                    let pattern = self.pattern(i);
                    for (path, best) in paths.iter().zip(lines.iter_mut()) {
                        if codeowners::covers(pattern, path) {
                            *best = (*best).max(Some(line));
                        }
                    }
                }
            }
            Some(())
        });
    }

    fn best_lines(
        &self,
        (view, walk): (&View, &Walk<'_>),
        who: &impl codeowners::Owners,
        valid: &mut HashMap<u32, Option<usize>, FixedState>,
        out: &mut Vec<Option<usize>>,
    ) {
        let mut head = |id: u32| {
            *valid
                .entry(id)
                .or_insert_with(|| self.last_valid(view.copies_of(id), who))
        };
        let mut memo: HashMap<u32, Option<usize>, FixedState> = HashMap::default();
        let mut best: Vec<Option<usize>> = vec![None; walk.parent.len()];
        for node in 1..walk.parent.len() {
            let mut line = walk
                .parent
                .get(node)
                .and_then(|&parent| best.get(parent as usize))
                .copied()
                .flatten();
            for &group in walk.hits_of(node) {
                line = line.max(walk.best(group, &mut memo, &mut head));
            }
            if let Some(at) = best.get_mut(node) {
                *at = line;
            }
        }
        out.extend(
            walk.files
                .iter()
                .map(|&file| best.get(file as usize).copied().flatten()),
        );
    }
}

const LAST: u8 = 0;
const ENDS: u8 = 1;
const HOLDS: u8 = 2;
const ROOT: u8 = 3;
const NAME: u8 = 4;
const FRAGMENT: usize = 8;
const NONE: u32 = u32::MAX;

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct Takes {
    file: bool,
    dir: bool,
}

impl Takes {
    fn of(shape: &Shape<'_>) -> Self {
        Self {
            file: shape.takes(true),
            dir: shape.takes(false),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Step {
    Glob,
    Segments,
    Done,
}

#[derive(Clone, Copy)]
enum Key {
    Keyed(u64),
    Loose(u32, bool),
    Checked(u32),
    None,
}

struct State {
    step: Step,
    glob: Range<u32>,
    text: u32,
    next: u32,
    first: u32,
    tokens: Range<u32>,
    quiet: u32,
    cut: u32,
    takes: Takes,
    key: Key,
}

type Mark = (usize, Range<usize>, Run);

const TAG: u32 = 29;
const PAYLOAD: u32 = (1 << TAG) - 1;
const CHAR: u32 = 0;
const ONE: u32 = 1;
const STAR: u32 = 2;
const EAT: u32 = 3;
const SKIP: u32 = 4;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Run {
    Star,
    Any,
    Segments,
}

enum Group {
    Head(u32),
    Heads(Box<[u32]>),
    Union(Box<[u32]>),
}

struct Groups<'g> {
    fixed: &'g [Group],
    added: Vec<Group>,
    unions: HashMap<Box<[u32]>, u32, FixedState>,
    full: usize,
    bytes: usize,
}

impl<'g> Groups<'g> {
    fn new(fixed: &'g [Group]) -> Self {
        Self {
            fixed,
            added: Vec::new(),
            unions: HashMap::default(),
            full: 0,
            bytes: 0,
        }
    }

    fn truncate(&mut self, len: usize) {
        let keep = len.saturating_sub(self.fixed.len()).min(self.added.len());
        self.full = self.full.max(self.unions.capacity());
        for group in self.added.drain(keep..) {
            match group {
                Group::Head(_) => {}
                Group::Heads(parts) => self.bytes -= size_of_val(&*parts),
                Group::Union(parts) => {
                    self.bytes -= 2 * size_of_val(&*parts);
                    self.unions.remove(&parts);
                }
            }
        }
    }

    fn mark(&self) -> (usize, usize, usize) {
        let slots = self.unions.capacity().max(self.full);
        (self.len(), self.added.capacity(), slots)
    }

    fn shrink(&mut self, (_, added, unions): (usize, usize, usize), room: &mut usize) {
        shrink_table_within(&mut self.unions, unions, (room, &mut self.full));
        shrink_list_within(&mut self.added, added, room);
    }

    fn len(&self) -> usize {
        self.fixed.len() + self.added.len()
    }

    fn get(&self, id: u32) -> Option<&Group> {
        let id = id as usize;
        self.fixed
            .get(id)
            .or_else(|| self.added.get(id.checked_sub(self.fixed.len())?))
    }

    fn held(&self) -> usize {
        self.bytes
            + self.added.capacity() * size_of::<Group>()
            + kept_bytes(&self.unions, self.full)
    }

    fn push(&mut self, group: Group) -> u32 {
        if let Group::Heads(parts) | Group::Union(parts) = &group {
            self.bytes += parts.len() * size_of::<u32>();
        }
        self.added.push(group);
        narrow(self.fixed.len() + self.added.len() - 1)
    }

    fn union(&mut self, parts: &mut Vec<u32>, room: &mut usize) -> Option<u32> {
        parts.sort_unstable();
        parts.dedup();
        if let [one] = *parts.as_slice() {
            return Some(one);
        }
        if let Some(&id) = self.unions.get(parts.as_slice()) {
            return Some(id);
        }
        reserve_within(&mut self.added, 1, room)?;
        let before = self.held();
        room.checked_sub(
            2 * size_of_val(parts.as_slice()) + kept_growth(&self.unions, 1, self.full),
        )?;
        let parts: Box<[u32]> = parts.as_slice().into();
        self.bytes += parts.len() * size_of::<u32>();
        let id = self.push(Group::Union(parts.clone()));
        self.unions.insert(parts, id);
        *room = (*room + before).checked_sub(self.held())?;
        Some(id)
    }

    fn union_of(
        &mut self,
        mut same: impl ExactSizeIterator<Item = u32>,
        (scratch, room): (&mut Vec<u32>, &mut usize),
    ) -> Option<u32> {
        if same.len() == 1 {
            return same.next();
        }
        scratch.clear();
        reserve_within(scratch, same.len(), room)?;
        scratch.extend(same);
        self.union(scratch, room)
    }
}

fn grouped(mut entries: Steps, groups: &mut Groups<'_>, room: &mut usize) -> Option<Steps> {
    let given = list_bytes(&entries);
    entries.sort_unstable();
    let heads = || entries.chunk_by(|a, b| a.0 == b.0);
    let shared: usize = heads()
        .filter(|same| same.len() > 1)
        .map(|same| same.len() * size_of::<u32>())
        .sum();
    let mut out = Vec::new();
    reserve_within(&mut out, heads().count(), room)?;
    reserve_within(&mut groups.added, heads().count(), room)?;
    *room = room.checked_sub(shared)?;
    for same in heads() {
        let group = match same {
            [(_, head)] => Group::Head(*head),
            _ => Group::Heads(same.iter().map(|&(_, head)| head).collect()),
        };
        if let Some(&(state, _)) = same.first() {
            out.push((state, groups.push(group)));
        }
    }
    *room += given;
    Some(out)
}

struct Segment<'p, 'k> {
    text: &'p str,
    chars: u32,
    keys: &'k [u64],
}

struct Stepper<'m, 'p> {
    groups: Groups<'m>,
    built: Built,
    memo: HashMap<(u32, &'p str), (u32, u32), FixedState>,
    parts: Vec<Stepped>,
    known: HashMap<Box<[u32]>, Stepped, FixedState>,
    fans: HashMap<(u32, u32), Stepped, FixedState>,
    sigs: HashMap<Box<[u32]>, (u32, u32), FixedState>,
    seen_sigs: HashSet<u64, FixedState>,
    merged: HashMap<Box<[u32]>, u32, FixedState>,
    uses: HashMap<u64, usize, FixedState>,
    keys: usize,
    sig: Vec<u32>,
    key: Vec<u32>,
    kept: Vec<u32>,
    found: Steps,
    joining: Vec<Stepped>,
    scratch: [Vec<u32>; 3],
    budget: usize,
    outside: usize,
}

impl<'m> Stepper<'m, '_> {
    fn new((groups, built): (Groups<'m>, Built), budget: usize) -> Self {
        Self {
            groups,
            built,
            memo: HashMap::default(),
            parts: Vec::new(),
            known: HashMap::default(),
            fans: HashMap::default(),
            sigs: HashMap::default(),
            seen_sigs: HashSet::default(),
            merged: HashMap::default(),
            uses: HashMap::default(),
            keys: 0,
            sig: Vec::new(),
            key: Vec::new(),
            kept: Vec::new(),
            found: Vec::new(),
            joining: Vec::new(),
            scratch: [Vec::new(), Vec::new(), Vec::new()],
            budget,
            outside: 0,
        }
    }

    fn held(&self) -> usize {
        let lists = self.sig.capacity() + self.key.capacity() + self.kept.capacity();
        let scratch: usize = self.scratch.iter().map(Vec::capacity).sum();
        table_bytes(&self.memo)
            + table_bytes(&self.known)
            + table_bytes(&self.fans)
            + table_bytes(&self.sigs)
            + set_bytes(&self.seen_sigs)
            + table_bytes(&self.merged)
            + table_bytes(&self.uses)
            + (self.parts.capacity() + self.joining.capacity()) * size_of::<Stepped>()
            + (lists + scratch) * size_of::<u32>()
            + self.found.capacity() * size_of::<(u32, u32)>()
            + self.keys
            + self.built.held()
            + self.groups.held()
            + self.outside
    }

    fn room(&self) -> Option<usize> {
        self.budget.checked_sub(self.held())
    }

    fn room_after(&self, more: usize) -> Option<usize> {
        self.room()?.checked_sub(more)
    }

    fn hold<T>(&mut self, list: &mut Vec<T>, more: usize) -> Option<()> {
        let before = list_bytes(list);
        reserve_within(list, more, &mut self.room()?)?;
        self.outside += list_bytes(list) - before;
        Some(())
    }

    fn lend<T>(&mut self, list: &Vec<T>) {
        self.outside += list_bytes(list);
    }

    fn release<T>(&mut self, list: &Vec<T>) {
        self.outside = self.outside.saturating_sub(list_bytes(list));
    }

    fn shrink_lent<T>(&mut self, list: &mut Vec<T>) {
        if self.room_after(shrink_bytes(list)).is_some() {
            self.release(list);
            list.shrink_to_fit();
            self.lend(list);
        }
    }
}

fn buckets(capacity: usize) -> usize {
    match capacity {
        0 => 0,
        1..4 => 4,
        4..8 => 8,
        8..15 => 16,
        _ => (capacity * 8 / 7).next_power_of_two(),
    }
}

const CONTROL_GROUP: usize = if cfg!(all(
    any(
        all(
            target_feature = "sse2",
            any(target_arch = "x86", target_arch = "x86_64")
        ),
        all(target_feature = "lsx", target_arch = "loongarch64"),
    ),
    not(miri),
)) {
    16
} else if cfg!(any(
    target_pointer_width = "64",
    target_arch = "aarch64",
    target_arch = "x86_64",
    target_arch = "wasm32",
)) {
    8
} else {
    4
};

fn slot_bytes(capacity: usize, entry: usize) -> usize {
    match buckets(capacity) {
        0 => 0,
        buckets => buckets * (entry + 1) + CONTROL_GROUP,
    }
}

fn slot_growth((len, capacity, full): (usize, usize, usize), more: usize, entry: usize) -> usize {
    let full = full.max(capacity);
    if len + more <= capacity || len + more <= full / 2 {
        return 0;
    }
    slot_bytes((len + more).max(full + 1), entry)
}

fn table_bytes<K, V, S>(table: &HashMap<K, V, S>) -> usize {
    kept_bytes(table, 0)
}

fn kept_bytes<K, V, S>(table: &HashMap<K, V, S>, full: usize) -> usize {
    slot_bytes(table.capacity().max(full), size_of::<(K, V)>())
}

fn set_bytes<K, S>(set: &HashSet<K, S>) -> usize {
    slot_bytes(set.capacity(), size_of::<K>())
}

fn table_growth<K, V, S>(table: &HashMap<K, V, S>, more: usize) -> usize {
    kept_growth(table, more, 0)
}

fn kept_growth<K, V, S>(table: &HashMap<K, V, S>, more: usize, full: usize) -> usize {
    let slots = (table.len(), table.capacity(), full);
    slot_growth(slots, more, size_of::<(K, V)>())
}

fn set_growth<K, S>(set: &HashSet<K, S>, more: usize) -> usize {
    slot_growth((set.len(), set.capacity(), 0), more, size_of::<K>())
}

fn vec_growth<T>(list: &Vec<T>, more: usize) -> usize {
    if list.len() + more <= list.capacity() {
        return 0;
    }
    (2 * list.capacity()).max(list.len() + more).max(4) * size_of::<T>()
}

type Steps = Vec<(u32, u32)>;

struct Fan {
    glob: Range<u32>,
    steps: Range<u32>,
}

#[derive(Default)]
struct Index {
    keyed: HashMap<u64, (u32, u32), FixedState>,
    fans: Vec<Fan>,
    steps: Steps,
    loose: Vec<(u32, bool, u32)>,
    span_keyed: HashMap<u64, (u32, u32), FixedState>,
    spans: Steps,
    checked: Vec<(u32, u32, u32)>,
}

impl Index {
    fn within(
        entries: Steps,
        states: &[State],
        groups: &mut Groups<'_>,
        (held, limit): (&mut usize, usize),
    ) -> Option<Self> {
        let given = list_bytes(&entries);
        let mut room = limit.checked_sub(*held + groups.held())?;
        let entries = grouped(entries, groups, &mut room)?;
        let index = Index::of(entries, states, (groups, &mut room))?;
        *held = (*held + index.bytes()).checked_sub(given)?;
        Some(index)
    }

    fn of(
        entries: Steps,
        states: &[State],
        (groups, room): (&mut Groups<'_>, &mut usize),
    ) -> Option<Self> {
        let first = |&(state, group): &(u32, u32)| {
            let first = states.get(state as usize)?.first;
            (first != NONE).then_some((first, group))
        };
        let mut firsts = Vec::new();
        reserve_within(&mut firsts, entries.iter().filter_map(first).count(), room)?;
        firsts.extend(entries.iter().filter_map(first));
        let all = || {
            let all = entries.iter().chain(&firsts);
            all.filter_map(|&(state, group)| Some((states.get(state as usize)?, state, group)))
        };
        let count = |kind: fn(&State) -> bool| all().filter(|&(at, ..)| kind(at)).count();
        let mut index = Self::default();
        let (mut keyed, mut loose, mut spans) = (Vec::new(), Vec::new(), Vec::new());
        let plain = |at: &State| matches!(at.key, Key::Keyed(_)) && at.tokens.is_empty();
        let spanned = |at: &State| matches!(at.key, Key::Keyed(_)) && !at.tokens.is_empty();
        reserve_within(&mut keyed, count(plain), room)?;
        reserve_within(&mut spans, count(spanned), room)?;
        reserve_within(
            &mut loose,
            count(|at| matches!(at.key, Key::Loose(..))),
            room,
        )?;
        let checked = count(|at| matches!(at.key, Key::Checked(_)));
        reserve_within(&mut index.checked, checked, room)?;
        for (at, state, group) in all() {
            match at.key {
                Key::Keyed(key) if at.tokens.is_empty() => {
                    keyed.push((key, at.text, at.next, group, state));
                }
                Key::Keyed(key) => spans.push((key, state, group)),
                Key::Loose(count, star) => loose.push((count, star, at.next, group)),
                Key::Checked(count) => index.checked.push((count, state, group)),
                Key::None => {}
            }
        }
        *room += list_bytes(&entries) + list_bytes(&firsts);
        drop((entries, firsts));
        keyed.sort_unstable();
        loose.sort_unstable();
        spans.sort_unstable();
        let fans = keyed.chunk_by(|a, b| (a.0, a.1) == (b.0, b.1)).count();
        let kinds = loose.chunk_by(|a, b| (a.0, a.1) == (b.0, b.1)).count();
        let steps = keyed
            .chunk_by(|a, b| (a.0, a.1, a.2) == (b.0, b.1, b.2))
            .count()
            + loose
                .chunk_by(|a, b| (a.0, a.1, a.2) == (b.0, b.1, b.2))
                .count();
        reserve_within(&mut index.fans, fans + kinds, room)?;
        reserve_within(&mut index.steps, steps, room)?;
        reserve_within(&mut index.loose, kinds, room)?;
        reserve_within(&mut index.spans, spans.len(), room)?;
        let keys = keyed.chunk_by(|a, b| a.0 == b.0).count();
        reserve_table_within(&mut index.keyed, keys, (room, 0))?;
        let keys = spans.chunk_by(|a, b| a.0 == b.0).count();
        reserve_table_within(&mut index.span_keyed, keys, (room, 0))?;
        let mut scratch = Vec::new();
        for same in keyed.chunk_by(|a, b| a.0 == b.0) {
            let from = narrow(index.fans.len());
            for fan in same.chunk_by(|a, b| a.1 == b.1) {
                let to = (&mut scratch, &mut *room);
                let steps = index.fan(fan, |e| (e.2, e.3), groups, to)?;
                let glob = fan.first().and_then(|e| states.get(e.4 as usize));
                let glob = glob.map_or(0..0, |at| at.glob.clone());
                index.fans.push(Fan { glob, steps });
            }
            if let Some(&(key, ..)) = same.first() {
                index.keyed.insert(key, (from, narrow(index.fans.len())));
            }
        }
        for kind in loose.chunk_by(|a, b| (a.0, a.1) == (b.0, b.1)) {
            let to = (&mut scratch, &mut *room);
            let steps = index.fan(kind, |e| (e.2, e.3), groups, to)?;
            if let Some(&(count, star, ..)) = kind.first() {
                index.loose.push((count, star, narrow(index.fans.len())));
                index.fans.push(Fan { glob: 0..0, steps });
            }
        }
        for same in spans.chunk_by(|a, b| a.0 == b.0) {
            let from = narrow(index.spans.len());
            index
                .spans
                .extend(same.iter().map(|&(_, state, group)| (state, group)));
            if let Some(&(key, ..)) = same.first() {
                index
                    .span_keyed
                    .insert(key, (from, narrow(index.spans.len())));
            }
        }
        *room += list_bytes(&keyed) + list_bytes(&loose) + list_bytes(&spans);
        *room += list_bytes(&scratch);
        Some(index)
    }

    fn fan<T>(
        &mut self,
        fan: &[T],
        step: impl Fn(&T) -> (u32, u32),
        groups: &mut Groups<'_>,
        (scratch, room): (&mut Vec<u32>, &mut usize),
    ) -> Option<Range<u32>> {
        let from = narrow(self.steps.len());
        for same in fan.chunk_by(|a, b| step(a).0 == step(b).0) {
            if let Some(first) = same.first() {
                let parts = same.iter().map(|e| step(e).1);
                let group = groups.union_of(parts, (&mut *scratch, &mut *room))?;
                self.steps.push((step(first).0, group));
            }
        }
        Some(from..narrow(self.steps.len()))
    }

    fn find(
        &self,
        (text, matcher): (&str, &Matcher),
        segment: &Segment<'_, '_>,
        (sig, out): (&mut Vec<u32>, &mut Steps),
        room: &mut usize,
    ) -> Option<usize> {
        let mut work = 0;
        for key in segment.keys {
            if let Some(&(from, to)) = self.keyed.get(key) {
                for i in from..to {
                    let Some(fan) = self.fans.get(i as usize) else {
                        continue;
                    };
                    work += 1;
                    let glob = text.get(wide(&fan.glob)).unwrap_or_default();
                    if codeowners_glob_within(glob, segment.text, *room)? {
                        push_within(sig, i, room)?;
                    }
                }
            }
            if let Some(&(from, to)) = self.span_keyed.get(key) {
                for &(state, group) in self
                    .spans
                    .get(from as usize..to as usize)
                    .unwrap_or_default()
                {
                    work += 1;
                    matcher.step_on(text, (state, group), segment.text, (out, room))?;
                }
            }
        }
        for &(count, star, fan) in &self.loose {
            if (star && count <= segment.chars) || count == segment.chars {
                push_within(sig, fan, room)?;
            }
        }
        for &(count, state, group) in &self.checked {
            if count <= segment.chars {
                work += 1;
                matcher.step_on(text, (state, group), segment.text, (out, room))?;
            }
        }
        Some(work)
    }

    fn expand(&self, sig: &[u32], out: &mut Steps, room: &mut usize) -> Option<()> {
        let fans = sig.iter().filter_map(|&fan| self.fans.get(fan as usize));
        reserve_within(out, fans.clone().map(|fan| fan.steps.len()).sum(), room)?;
        for fan in fans {
            out.extend_from_slice(self.steps.get(wide(&fan.steps)).unwrap_or_default());
        }
        Some(())
    }

    fn bytes(&self) -> usize {
        table_bytes(&self.keyed)
            + table_bytes(&self.span_keyed)
            + self.fans.capacity() * size_of::<Fan>()
            + (self.steps.capacity() + self.spans.capacity()) * size_of::<(u32, u32)>()
            + self.loose.capacity() * size_of::<(u32, bool, u32)>()
            + self.checked.capacity() * size_of::<(u32, u32, u32)>()
    }
}

struct Built {
    first: usize,
    indexes: Vec<Index>,
    entries: Vec<Box<[(u32, u32)]>>,
    ids: HashMap<Box<[(u32, u32)]>, u32, FixedState>,
    full: usize,
    bytes: usize,
}

impl Built {
    fn after(first: usize) -> Self {
        Self {
            first,
            indexes: Vec::new(),
            entries: Vec::new(),
            ids: HashMap::default(),
            full: 0,
            bytes: 0,
        }
    }

    fn truncate(&mut self, next: usize) {
        let keep = next.saturating_sub(self.first).min(self.indexes.len());
        self.full = self.full.max(self.ids.capacity());
        for (index, key) in self.indexes.drain(keep..).zip(self.entries.drain(keep..)) {
            self.bytes -= index.bytes() + 2 * size_of_val(&*key);
            self.ids.remove(&key);
        }
    }

    fn mark(&self) -> (usize, [usize; 3]) {
        let slots = self.ids.capacity().max(self.full);
        let lists = (self.indexes.capacity(), self.entries.capacity());
        (self.next(), [lists.0, lists.1, slots])
    }

    fn shrink(&mut self, (_, [indexes, entries, ids]): (usize, [usize; 3]), room: &mut usize) {
        shrink_table_within(&mut self.ids, ids, (room, &mut self.full));
        shrink_list_within(&mut self.indexes, indexes, room);
        shrink_list_within(&mut self.entries, entries, room);
    }

    fn next(&self) -> usize {
        self.first + self.indexes.len()
    }

    fn index(&self, id: u32) -> Option<&Index> {
        self.indexes.get((id as usize).checked_sub(self.first)?)
    }

    fn held(&self) -> usize {
        self.bytes
            + self.indexes.capacity() * size_of::<Index>()
            + self.entries.capacity() * size_of::<Box<[(u32, u32)]>>()
            + kept_bytes(&self.ids, self.full)
    }

    fn add(
        &mut self,
        entries: Steps,
        (states, room): (&[State], &mut usize),
        groups: &mut Groups<'_>,
    ) -> Option<u32> {
        let given = list_bytes(&entries);
        if let Some(&id) = self.ids.get(entries.as_slice()) {
            *room += given;
            return Some(id);
        }
        let before = self.held() + groups.held();
        let mut left = *room;
        reserve_within(&mut self.indexes, 1, &mut left)?;
        reserve_within(&mut self.entries, 1, &mut left)?;
        reserve_table_within(&mut self.ids, 1, (&mut left, self.full))?;
        let keys = 2 * size_of_val(entries.as_slice());
        left = left.checked_sub(keys)?;
        let key: Box<[(u32, u32)]> = entries.as_slice().into();
        let copy = key.clone();
        let index = Index::of(entries, states, (groups, &mut left))?;
        self.bytes += index.bytes() + keys;
        let id = narrow(self.next());
        self.indexes.push(index);
        self.entries.push(copy);
        self.ids.insert(key, id);
        *room = (*room + before + given).checked_sub(self.held() + groups.held())?;
        Some(id)
    }

    fn entries_of(&self, id: u32) -> Option<&[(u32, u32)]> {
        let at = (id as usize).checked_sub(self.first)?;
        self.entries.get(at).map(AsRef::as_ref)
    }
}

struct Matcher {
    states: Vec<State>,
    tokens: Vec<u32>,
    exits: Vec<(u32, u32)>,
    groups: Vec<Group>,
    start: Index,
    anywhere: Index,
    ends: Vec<usize>,
    holds: Vec<usize>,
    known: HashSet<u64, FixedState>,
    wide: Built,
    wide_fans: HashMap<(u32, u32), Stepped, FixedState>,
}

struct Node {
    parent: u32,
    path: u32,
    end: u32,
    file: bool,
}

struct Walk<'m> {
    groups: Groups<'m>,
    parent: Vec<u32>,
    hit_ends: Vec<u32>,
    hits: Vec<u32>,
    files: Vec<u32>,
}

impl Matcher {
    fn of(
        text: &str,
        all: &[Rule],
        heads: &[u32],
        (shared, limit): (usize, usize),
    ) -> Option<Self> {
        if Build::first_bytes(heads.len()) > limit {
            return None;
        }
        let mut build = Build::new(text, heads.len());
        let (mut start, mut anywhere): (Steps, Steps) = (Vec::new(), Vec::new());
        for (id, &head) in (0_u32..).zip(heads) {
            let Some(rule) = all.get(head as usize) else {
                continue;
            };
            let pattern = text.get(wide(&rule.pattern)).unwrap_or_default();
            let Some(shape) = Shape::of(pattern) else {
                continue;
            };
            let parts = shape.anchored.then(|| parts(shape.core.as_bytes()));
            if parts.is_some_and(|(slashes, ..)| slashes >= MAX_SEGMENTS) {
                continue;
            }
            let lists = (start.capacity() + anywhere.capacity()) * size_of::<(u32, u32)>();
            if build.held() + build.most(shape.core.len(), parts) + lists > limit {
                return None;
            }
            let from =
                rule.pattern.start as usize + pattern.len() - pattern.trim_start_matches('/').len();
            let core = from..from + shape.core.len();
            let state = build.pattern(core, shape.anchored, Takes::of(&shape));
            let (list, entry) = match build.states.get(state as usize) {
                Some(at) if at.step == Step::Segments => (&mut anywhere, (at.next, id)),
                Some(_) if shape.anchored => (&mut start, (state, id)),
                Some(_) => (&mut anywhere, (state, id)),
                None => continue,
            };
            if build.held() + lists + vec_growth(list, 1) > limit {
                return None;
            }
            list.push(entry);
        }
        let lists = (start.capacity() + anywhere.capacity()) * size_of::<(u32, u32)>();
        let Build {
            mut states,
            tokens,
            exits,
            texts,
            globs,
            regions,
            scopes,
            done,
            ..
        } = build;
        drop((texts, globs, regions, scopes, done));
        let mut held = states.capacity() * size_of::<State>()
            + tokens.capacity() * size_of::<u32>()
            + exits.capacity() * size_of::<(u32, u32)>()
            + lists;
        let (ends, holds) = choose_keys(text, &mut states, (held, limit))?;
        held += (ends.capacity() + holds.capacity()) * size_of::<usize>();
        let keyed = states
            .iter()
            .filter(|at| matches!(at.key, Key::Keyed(_)))
            .count();
        if held + slot_bytes(keyed, size_of::<u64>()) > limit {
            return None;
        }
        let mut known = HashSet::with_capacity_and_hasher(keyed, FixedState::default());
        known.extend(states.iter().filter_map(|at| match at.key {
            Key::Keyed(key) => Some(key),
            _ => None,
        }));
        held += set_bytes(&known);
        let mut groups = Groups::new(&[]);
        let start = Index::within(start, &states, &mut groups, (&mut held, limit))?;
        let anywhere = Index::within(anywhere, &states, &mut groups, (&mut held, limit))?;
        let mut matcher = Self {
            states,
            tokens,
            exits,
            groups: Vec::new(),
            start,
            anywhere,
            ends,
            holds,
            known,
            wide: Built::after(2),
            wide_fans: HashMap::default(),
        };
        let room = shared.min(limit.checked_sub(held + groups.held())?);
        (matcher.wide, matcher.wide_fans) = matcher.wide_steps(&mut groups, room);
        matcher.groups = groups.added;
        Some(matcher)
    }

    fn wide_steps(
        &self,
        groups: &mut Groups<'_>,
        budget: usize,
    ) -> (Built, HashMap<(u32, u32), Stepped, FixedState>) {
        let mut wide = Built::after(2);
        let mut fans = HashMap::default();
        let (mut found, mut scratch): (Steps, [Vec<u32>; 3]) = Default::default();
        let base = groups.held();
        let held = |wide: &Built, groups: &Groups<'_>, fans: &HashMap<_, _, _>, lists: usize| {
            wide.held() + groups.held().saturating_sub(base) + table_bytes(fans) + lists
        };
        for (source, index) in [(START, &self.start), (ANYWHERE, &self.anywhere)] {
            for (fan, at) in (0_u32..).zip(&index.fans) {
                let lists = list_bytes(&found) + scratch.iter().map(list_bytes).sum::<usize>();
                let Some(mut room) = budget
                    .checked_sub(held(&wide, groups, &fans, lists))
                    .filter(|_| at.steps.len() > CHEAP)
                else {
                    continue;
                };
                let marks = (groups.mark(), wide.mark());
                let lists_marks = (found.capacity(), scratch.each_ref().map(Vec::capacity));
                found.clear();
                let stepped = match index.expand(&[fan], &mut found, &mut room) {
                    Some(()) => {
                        let fanned = (found.as_mut_slice(), room);
                        self.stepped(fanned, (groups, &mut wide), &mut scratch)
                    }
                    None => None,
                };
                let lists = list_bytes(&found) + scratch.iter().map(list_bytes).sum::<usize>();
                let kept = held(&wide, groups, &fans, lists) + table_growth(&fans, 1);
                if let Some(stepped) = stepped.filter(|_| kept <= budget) {
                    fans.insert((source, fan), stepped);
                    continue;
                }
                groups.truncate(marks.0.0);
                wide.truncate(marks.1.0);
                renew(&mut found, lists_marks.0);
                for (list, capacity) in scratch.iter_mut().zip(lists_marks.1) {
                    renew(list, capacity);
                }
                let lists = list_bytes(&found) + scratch.iter().map(list_bytes).sum::<usize>();
                let mut room = budget.saturating_sub(held(&wide, groups, &fans, lists));
                groups.shrink(marks.0, &mut room);
                wide.shrink(marks.1, &mut room);
            }
        }
        (wide, fans)
    }

    fn segment<'p, 'k>(
        &self,
        at: &mut Stepper,
        text: &'p str,
        keys: &'k mut Vec<u64>,
    ) -> Option<Segment<'p, 'k>> {
        let chars = narrow(text.chars().count());
        let before = list_bytes(keys);
        let made = self.keys(text, chars, keys, &mut at.room()?);
        at.outside += list_bytes(keys) - before;
        made?;
        Some(Segment { text, chars, keys })
    }

    fn keys(&self, segment: &str, chars: u32, out: &mut Vec<u64>, room: &mut usize) -> Option<()> {
        out.clear();
        let bytes = segment.as_bytes();
        let (mut sorted, mut cramped) = (0, false);
        let mut add = |kind: u8, part: &[u8]| {
            for key in [key_of(kind, part, 0), key_of(kind, part, chars)] {
                let seen = |keys: &[u64]| keys.binary_search(&key).is_ok();
                if !self.known.contains(&key) || seen(out.get(..sorted).unwrap_or_default()) {
                    continue;
                }
                if cramped {
                    add_to_runs(out, sorted, key)?;
                    continue;
                }
                if out.len() == out.capacity() {
                    let recent = 4 * (out.len() - sorted) < out.capacity();
                    if !recent || reserve_within(out, out.capacity(), room).is_none() {
                        cramped = recent;
                        out.sort_unstable();
                        out.dedup();
                        sorted = out.len();
                        if seen(out.as_slice()) {
                            continue;
                        }
                    }
                }
                push_within(out, key, room)?;
            }
            Some(())
        };
        add(LAST, bytes)?;
        for &len in self.ends.iter().take_while(|&&len| len <= bytes.len()) {
            add(ENDS, bytes.get(bytes.len() - len..).unwrap_or_default())?;
        }
        for &len in self.holds.iter().take_while(|&&len| len <= bytes.len()) {
            for part in bytes.windows(len) {
                add(HOLDS, part)?;
            }
        }
        out.sort_unstable();
        out.dedup();
        Some(())
    }

    fn index<'s>(&'s self, built: &'s Built, source: u32) -> Option<&'s Index> {
        match source {
            START => Some(&self.start),
            ANYWHERE => Some(&self.anywhere),
            _ => self.wide.index(source).or_else(|| built.index(source)),
        }
    }

    fn entries_of<'s>(&'s self, built: &'s Built, id: u32) -> &'s [(u32, u32)] {
        self.wide
            .entries_of(id)
            .or_else(|| built.entries_of(id))
            .unwrap_or_default()
    }

    fn step<'p>(
        &self,
        text: &str,
        at: &mut Stepper<'_, 'p>,
        source: u32,
        segment: &Segment<'p, '_>,
        out: &mut Vec<Stepped>,
    ) -> Option<()> {
        out.clear();
        let seen = match at.memo.get(&(source, segment.text)) {
            Some(&(from, to)) if from != NONE => {
                at.hold(out, (to - from) as usize)?;
                out.extend_from_slice(at.parts.get(from as usize..to as usize)?);
                return Some(());
            }
            marked => marked.is_some(),
        };
        at.sig.clear();
        at.found.clear();
        let mut work = 0;
        if let Some(index) = self.index(&at.built, source) {
            let mut room = at.room()?;
            let found = (&mut at.sig, &mut at.found);
            work = index.find((text, self), segment, found, &mut room)?;
        }
        if !at.found.is_empty() {
            let stepped = self.found_step(at, source)?;
            at.hold(out, 1)?;
            out.push(stepped);
        }
        if !at.sig.is_empty() {
            self.sig_steps(at, source, out)?;
        }
        joined(at, out)?;
        let shared = out
            .iter()
            .any(|stepped| stepped.frame.is_some() || stepped.scope.is_some());
        if source != START && (shared || work > CHEAP) {
            if out.len() > CHEAP && !seen {
                at.room_after(table_growth(&at.memo, 1))?;
                at.memo.insert((source, segment.text), (NONE, NONE));
                return Some(());
            }
            at.room_after(vec_growth(&at.parts, out.len()))?;
            let from = narrow(at.parts.len());
            at.parts.extend_from_slice(out);
            if !seen {
                at.room_after(table_growth(&at.memo, 1))?;
            }
            let span = (from, narrow(at.parts.len()));
            at.memo
                .entry((source, segment.text))
                .and_modify(|marked| *marked = span)
                .or_insert(span);
        }
        Some(())
    }

    fn sig_steps(
        &self,
        at: &mut Stepper<'_, '_>,
        source: u32,
        out: &mut Vec<Stepped>,
    ) -> Option<()> {
        at.sig.sort_unstable();
        let cached = at.sig.len() > CHEAP;
        if cached {
            at.key.clear();
            let mut room = at.room()?;
            reserve_within(&mut at.key, 1 + at.sig.len(), &mut room)?;
            at.key.push(source);
            at.key.extend_from_slice(&at.sig);
            if let Some(&(from, to)) = at.sigs.get(at.key.as_slice()) {
                at.hold(out, (to - from) as usize)?;
                out.extend_from_slice(at.parts.get(from as usize..to as usize)?);
                return Some(());
            }
        }
        let mut joining = std::mem::take(&mut at.joining);
        joining.clear();
        at.lend(&joining);
        at.hold(&mut joining, at.sig.len())?;
        for i in 0..at.sig.len() {
            let fan = *at.sig.get(i)?;
            joining.push(self.fan_step(at, source, fan)?);
        }
        joined(at, &mut joining)?;
        if cached && (joining.len() <= CHEAP || seen_before(at)?) {
            at.room_after(vec_growth(&at.parts, joining.len()))?;
            let from = narrow(at.parts.len());
            at.parts.extend_from_slice(&joining);
            let key_bytes = size_of_val(at.key.as_slice());
            at.room_after(table_growth(&at.sigs, 1) + key_bytes)?;
            at.keys += key_bytes;
            at.sigs
                .insert(at.key.as_slice().into(), (from, narrow(at.parts.len())));
        }
        at.hold(out, joining.len())?;
        out.extend_from_slice(&joining);
        at.release(&joining);
        at.joining = joining;
        Some(())
    }

    fn fan_step(&self, at: &mut Stepper<'_, '_>, source: u32, fan: u32) -> Option<Stepped> {
        if let Some(&stepped) = self
            .wide_fans
            .get(&(source, fan))
            .or_else(|| at.fans.get(&(source, fan)))
        {
            return Some(stepped);
        }
        at.found.clear();
        let mut room = at.room()?;
        if let Some(index) = self.index(&at.built, source) {
            index.expand(&[fan], &mut at.found, &mut room)?;
        }
        let room = at.room()?;
        let stepped = self.stepped(
            (&mut at.found, room),
            (&mut at.groups, &mut at.built),
            &mut at.scratch,
        )?;
        at.room_after(table_growth(&at.fans, 1))?;
        at.fans.insert((source, fan), stepped);
        Some(stepped)
    }

    fn found_step(&self, at: &mut Stepper<'_, '_>, source: u32) -> Option<Stepped> {
        at.found.sort_unstable();
        at.found.dedup();
        let cached = at.found.len() > CHEAP
            || at.found.iter().any(|&(state, _)| {
                self.states
                    .get(state as usize)
                    .is_some_and(|state| !matches!(state.step, Step::Done))
            });
        if cached {
            at.key.clear();
            let mut room = at.room()?;
            reserve_within(&mut at.key, 1 + 2 * at.found.len(), &mut room)?;
            at.key.push(source);
            at.key
                .extend(at.found.iter().flat_map(|&(state, group)| [state, group]));
            if let Some(&stepped) = at.known.get(at.key.as_slice()) {
                return Some(stepped);
            }
        }
        let room = at.room()?;
        let stepped = self.stepped(
            (&mut at.found, room),
            (&mut at.groups, &mut at.built),
            &mut at.scratch,
        )?;
        if cached {
            let key_bytes = at.key.len() * size_of::<u32>();
            at.room_after(table_growth(&at.known, 1) + key_bytes)?;
            at.keys += key_bytes;
            at.known.insert(at.key.as_slice().into(), stepped);
        }
        Some(stepped)
    }

    fn merge(&self, at: &mut Stepper<'_, '_>, ids: &mut Vec<u32>, readers: usize) -> Option<()> {
        if ids.len() < 2 {
            return Some(());
        }
        let mut kept = std::mem::take(&mut at.kept);
        kept.clear();
        at.lend(&kept);
        for block in ids.chunk_by(|a, b| a / BLOCK == b / BLOCK) {
            match self.merged_block(at, block, readers)? {
                NONE => {
                    at.hold(&mut kept, block.len())?;
                    kept.extend_from_slice(block);
                }
                id => {
                    at.hold(&mut kept, 1)?;
                    kept.push(id);
                }
            }
        }
        kept.sort_unstable();
        let shrank = kept.len() < ids.len();
        std::mem::swap(ids, &mut kept);
        at.release(&kept);
        at.kept = kept;
        let spans = ids.first().map(|first| first / BLOCK) != ids.last().map(|last| last / BLOCK);
        if ids.len() > 1 && (shrank || spans) {
            let id = self.merged_block(at, ids, readers)?;
            if id != NONE {
                ids.clear();
                ids.push(id);
            }
        }
        Some(())
    }

    fn settle(
        &self,
        at: &mut Stepper<'_, '_>,
        (frame, scopes): (&mut Vec<u32>, &mut Vec<u32>),
        sources: &[u32],
        (readers, under): (usize, usize),
    ) -> Option<()> {
        frame.sort_unstable();
        frame.dedup();
        scopes.sort_unstable();
        scopes.dedup();
        scopes.retain(|scope| !sources.contains(scope));
        self.merge(at, frame, readers)?;
        self.merge(at, scopes, under)
    }

    fn merged_block(&self, at: &mut Stepper<'_, '_>, block: &[u32], readers: usize) -> Option<u32> {
        if block.len() < 2 {
            return Some(NONE);
        }
        if let Some(&id) = at.merged.get(block) {
            return Some(id);
        }
        let hash = FixedState::default().hash_one(block);
        if !at.uses.contains_key(&hash) {
            at.room_after(table_growth(&at.uses, 1))?;
        }
        let uses = at.uses.entry(hash).or_insert(0);
        *uses = uses.saturating_add(readers);
        let total: usize = block
            .iter()
            .map(|&id| self.entries_of(&at.built, id).len())
            .sum();
        if total > MERGE.saturating_mul(*uses).saturating_mul(block.len() - 1) {
            return Some(NONE);
        }
        let mut room = at.room_after(total * size_of::<(u32, u32)>())?;
        let mut entries = Vec::with_capacity(total);
        for &id in block {
            entries.extend_from_slice(self.entries_of(&at.built, id));
        }
        entries.sort_unstable();
        entries.dedup();
        let id = at
            .built
            .add(entries, (&self.states, &mut room), &mut at.groups)?;
        let key_bytes = size_of_val(block);
        at.room_after(table_growth(&at.merged, 1) + key_bytes)?;
        at.keys += key_bytes;
        at.merged.insert(block.into(), id);
        Some(id)
    }

    fn walk(
        &self,
        text: &str,
        paths: &[impl AsRef<str>],
        budget: usize,
    ) -> Result<Walk<'_>, usize> {
        let fixed = (Groups::new(&self.groups), Built::after(self.wide.next()));
        let mut at = Stepper::new(fixed, budget);
        let Some(((nodes, children, files), tree)) = at.room().and_then(|room| trie(paths, room))
        else {
            return Err(at.held());
        };
        at.outside = tree;
        let Some(mut hits) = self.hits(text, paths, (&nodes, &children), &mut at) else {
            return Err(at.held());
        };
        at.outside = tree + list_bytes(&hits);
        if at.room_after(2 * nodes.len() * size_of::<u32>()).is_none() {
            return Err(at.held());
        }
        hits.sort_unstable();
        hits.dedup();
        Ok(Walk {
            groups: at.groups,
            parent: nodes.iter().map(|node| node.parent).collect(),
            hit_ends: ends_of(&hits, nodes.len()),
            hits: hits.into_iter().map(|(_, group)| group).collect(),
            files,
        })
    }

    fn hits<'p>(
        &self,
        text: &str,
        paths: &'p [impl AsRef<str>],
        (nodes, children): (&[Node], &[Vec<u32>]),
        at: &mut Stepper<'_, 'p>,
    ) -> Option<Vec<(u32, u32)>> {
        at.room_after(nodes.len() * WALK_NODE)?;
        let mut frames: Vec<Vec<u32>> = vec![Vec::new(); nodes.len()];
        let mut link = vec![0_u32; nodes.len()];
        let below = below(nodes);
        at.lend(&frames);
        at.lend(&link);
        at.lend(&below);
        let base = at.outside;
        if let Some(root) = frames.first_mut() {
            at.hold(root, 1)?;
            root.push(START);
        }
        let mut chains = Vec::new();
        at.hold(&mut chains, 1)?;
        chains.push((ANYWHERE, NONE));
        let (mut hits, mut keys, mut sources) = (Vec::new(), Vec::new(), Vec::new());
        let (mut parts, mut scopes, mut found) = (Vec::new(), Vec::new(), Vec::new());
        for (n, kids) in children.iter().enumerate() {
            if kids.is_empty() {
                continue;
            }
            let outer = link.get(n).copied().unwrap_or(NONE);
            let frame = frames.get_mut(n).map_or_else(Vec::new, std::mem::take);
            let up = chained(&chains, outer);
            sources.clear();
            at.hold(&mut sources, frame.len() + up.clone().count())?;
            sources.extend_from_slice(&frame);
            sources.extend(up);
            at.release(&frame);
            drop(frame);
            for &c in kids {
                let Some(node) = nodes.get(c as usize) else {
                    continue;
                };
                let segment = self.segment(at, name_of(paths, node), &mut keys)?;
                let (mut frame, mut inner) = (Vec::new(), outer);
                scopes.clear();
                for &source in &sources {
                    self.step(text, at, source, &segment, &mut parts)?;
                    at.hold(&mut found, parts.len())?;
                    if !node.file {
                        at.hold(&mut frame, parts.len())?;
                        at.hold(&mut scopes, parts.len())?;
                    }
                    for stepped in &parts {
                        found.extend(if node.file { stepped.file } else { stepped.dir });
                        if node.file {
                            continue;
                        }
                        frame.extend(stepped.frame);
                        scopes.extend(stepped.scope);
                    }
                }
                let readers = children.get(c as usize).map_or(0, Vec::len);
                let under = below.get(c as usize).copied().unwrap_or(0);
                hit(at, (c, &mut found), &mut hits)?;
                self.settle(at, (&mut frame, &mut scopes), &sources, (readers, under))?;
                at.hold(&mut chains, scopes.len())?;
                for &scope in scopes.iter().filter(|scope| !sources.contains(scope)) {
                    chains.push((scope, inner));
                    inner = narrow(chains.len() - 1);
                }
                at.shrink_lent(&mut frame);
                if let Some(at) = frames.get_mut(c as usize) {
                    *at = frame;
                }
                if let Some(at) = link.get_mut(c as usize) {
                    *at = inner;
                }
            }
        }
        debug_assert_eq!(
            at.outside,
            base + list_bytes(&chains)
                + list_bytes(&hits)
                + list_bytes(&keys)
                + list_bytes(&sources)
                + list_bytes(&parts)
                + list_bytes(&scopes)
                + list_bytes(&found)
                + frames.iter().map(list_bytes).sum::<usize>()
        );
        Some(hits)
    }
}

fn seen_before(at: &mut Stepper<'_, '_>) -> Option<bool> {
    let hash = FixedState::default().hash_one(at.key.as_slice());
    if at.seen_sigs.contains(&hash) {
        return Some(true);
    }
    at.room_after(set_growth(&at.seen_sigs, 1))?;
    at.seen_sigs.insert(hash);
    Some(false)
}

fn joined(at: &mut Stepper<'_, '_>, out: &mut Vec<Stepped>) -> Option<()> {
    let hits = out
        .iter()
        .filter(|part| part.file.is_some() || part.dir.is_some())
        .count();
    if hits < 2 {
        return Some(());
    }
    let alike = out.iter().all(|part| part.file == part.dir);
    let files = out.iter().filter(|part| part.file.is_some()).count();
    let dirs = out
        .iter()
        .filter(|part| part.dir.is_some() && !alike)
        .count();
    let mut room = at.room()?;
    let [file, dir, _] = &mut at.scratch;
    file.clear();
    dir.clear();
    reserve_within(file, files, &mut room)?;
    reserve_within(dir, dirs, &mut room)?;
    for part in out.iter_mut() {
        file.extend(part.file.take());
        dir.extend(part.dir.take().filter(|_| !alike));
    }
    let same = alike || file == dir;
    let mut joined = Stepped::default();
    if !file.is_empty() {
        joined.file = Some(at.groups.union(file, &mut room)?);
    }
    if same {
        joined.dir = joined.file;
    } else if !dir.is_empty() {
        joined.dir = Some(at.groups.union(dir, &mut room)?);
    }
    out.retain(|part| part.frame.is_some() || part.scope.is_some());
    at.hold(out, 1)?;
    out.push(joined);
    Some(())
}

fn hit(
    at: &mut Stepper<'_, '_>,
    (node, found): (u32, &mut Vec<u32>),
    hits: &mut Vec<(u32, u32)>,
) -> Option<()> {
    found.sort_unstable();
    found.dedup();
    at.hold(hits, found.len())?;
    hits.extend(found.drain(..).map(|group| (node, group)));
    Some(())
}

fn closure(
    (tokens, quiet): (&[u32], u32),
    from: &[u32],
    (into, crossed): (&mut Vec<u32>, &mut Vec<u32>),
    room: &mut usize,
) -> Option<()> {
    into.clear();
    let mut from = from.iter().copied().peekable();
    let mut carry = NONE;
    loop {
        let ahead = from.peek().copied().unwrap_or(NONE);
        let p = ahead.min(carry);
        if p == NONE {
            return Some(());
        }
        if ahead == p {
            from.next();
        }
        if carry == p {
            carry = NONE;
        }
        if into.last() == Some(&p) {
            continue;
        }
        into.push(p);
        let Some(&token) = tokens.get(p as usize) else {
            continue;
        };
        let tag = token >> TAG;
        if matches!(tag, STAR | EAT | SKIP) {
            if tag == SKIP && p >= quiet {
                push_within(crossed, token & PAYLOAD, room)?;
            }
            carry = p + 1;
        }
    }
}

fn add_to_runs(out: &mut Vec<u64>, sorted: usize, key: u64) -> Option<()> {
    let mut runs = out.get(sorted..).unwrap_or_default();
    while let Some((run, rest)) = runs
        .len()
        .checked_ilog2()
        .and_then(|top| runs.split_at_checked(1 << top))
    {
        if run.binary_search(&key).is_ok() {
            return Some(());
        }
        runs = rest;
    }
    if out.len() == out.capacity() {
        return None;
    }
    out.push(key);
    let merged = 1 << (out.len() - sorted).trailing_zeros();
    let from = out.len() - merged;
    out.get_mut(from..)?.sort_unstable();
    Some(())
}

fn renew<T>(list: &mut Vec<T>, capacity: usize) {
    list.clear();
    if list.capacity() > capacity {
        drop(std::mem::take(list));
        *list = Vec::with_capacity(capacity);
    }
}

fn push_within<T>(list: &mut Vec<T>, item: T, room: &mut usize) -> Option<()> {
    reserve_within(list, 1, room)?;
    list.push(item);
    Some(())
}

fn reserve_within<T>(list: &mut Vec<T>, more: usize, room: &mut usize) -> Option<()> {
    if list.len() + more > list.capacity() {
        room.checked_sub(vec_growth(list, more))?;
        let before = list_bytes(list);
        list.reserve(more);
        *room = (*room + before).checked_sub(list_bytes(list))?;
    }
    Some(())
}

fn chained(chains: &[(u32, u32)], chain: u32) -> impl Iterator<Item = u32> + Clone {
    std::iter::successors(chains.get(chain as usize), |&&(_, up)| {
        chains.get(up as usize)
    })
    .map(|&(index, _)| index)
}

fn name_of<'p>(paths: &'p [impl AsRef<str>], node: &Node) -> &'p str {
    let path = paths.get(node.path as usize).map_or("", AsRef::as_ref);
    let prefix = path.get(..node.end as usize).unwrap_or_default();
    prefix.rsplit('/').next().unwrap_or(prefix)
}

const WALK_NODE: usize = size_of::<Vec<u32>>() + size_of::<u32>() + size_of::<usize>();

fn below(nodes: &[Node]) -> Vec<usize> {
    let mut below = vec![0_usize; nodes.len()];
    for (n, node) in nodes.iter().enumerate().skip(1).rev() {
        let under = below.get(n).copied().unwrap_or(0) + 1;
        if let Some(up) = below.get_mut(node.parent as usize) {
            *up += under;
        }
    }
    below
}

fn ends_of(sorted: &[(u32, u32)], nodes: usize) -> Vec<u32> {
    let mut ends = vec![0; nodes];
    for &(node, _) in sorted {
        if let Some(end) = ends.get_mut(node as usize) {
            *end += 1;
        }
    }
    let mut total = 0;
    for end in &mut ends {
        total += *end;
        *end = total;
    }
    ends
}

impl Matcher {
    fn step_on(
        &self,
        text: &str,
        (state, group): (u32, u32),
        name: &str,
        (out, room): (&mut Steps, &mut usize),
    ) -> Option<()> {
        let Some(at) = self.states.get(state as usize) else {
            return Some(());
        };
        if at.tokens.is_empty() {
            let glob = text.get(wide(&at.glob)).unwrap_or_default();
            if codeowners_glob_within(glob, name, *room)? {
                push_within(out, (at.next, group), room)?;
            }
            return Some(());
        }
        let tokens = self.tokens.get(wide(&at.tokens)).unwrap_or_default();
        let positions = tokens.len() + 1;
        let mut spare = room.checked_sub(2 * positions * size_of::<u32>())?;
        let (mut active, mut next) = (Vec::with_capacity(positions), Vec::with_capacity(positions));
        next.push(0);
        let mut crossed = Vec::new();
        let mut close = |from: &[u32], active: &mut Vec<u32>, crossed: &mut Vec<u32>| {
            closure((tokens, at.quiet), from, (active, crossed), &mut spare)?;
            if crossed.len() > 2 * positions {
                crossed.sort_unstable();
                crossed.dedup();
            }
            Some(())
        };
        close(&next, &mut active, &mut crossed)?;
        for ch in name.chars() {
            if active.is_empty() {
                break;
            }
            next.clear();
            for &p in &active {
                let Some(&token) = tokens.get(p as usize) else {
                    continue;
                };
                match token >> TAG {
                    CHAR if token & PAYLOAD == u32::from(ch) => next.push(p + 1),
                    ONE => next.push(p + 1),
                    STAR | EAT => next.push(p),
                    _ => {}
                }
            }
            close(&next, &mut active, &mut crossed)?;
        }
        drop(next);
        spare += positions * size_of::<u32>();
        for &p in &active {
            let Some(&token) = tokens.get(p as usize) else {
                continue;
            };
            if token >> TAG == EAT && p >= at.quiet {
                push_within(&mut crossed, token & PAYLOAD, &mut spare)?;
            }
        }
        crossed.sort_unstable();
        crossed.dedup();
        let accept = active.last() == Some(&narrow(tokens.len()));
        drop(active);
        spare += positions * size_of::<u32>();
        let more = usize::from(accept) + crossed.len();
        spare.checked_sub(vec_growth(out, more))?;
        let before = list_bytes(out);
        out.reserve(more);
        if accept {
            out.push((at.next, group));
        }
        out.extend(
            crossed
                .iter()
                .filter_map(|&exit| self.exits.get(exit as usize))
                .map(|&(_, target)| (target, group)),
        );
        *room = (*room + before).checked_sub(list_bytes(out))?;
        Some(())
    }

    fn stepped(
        &self,
        (found, mut room): (&mut [(u32, u32)], usize),
        (groups, built): (&mut Groups<'_>, &mut Built),
        scratch: &mut [Vec<u32>; 3],
    ) -> Option<Stepped> {
        let mut stepped = Stepped::default();
        if found.is_empty() {
            return Some(stepped);
        }
        found.sort_unstable();
        let [file, dir, parts] = scratch;
        file.clear();
        dir.clear();
        let (mut plain, mut enclosed) = (Vec::new(), Vec::new());
        for same in found.chunk_by(|a, b| a.0 == b.0) {
            let Some(&(state, _)) = same.first() else {
                continue;
            };
            let Some(at) = self.states.get(state as usize) else {
                continue;
            };
            let same = same.iter().map(|&(_, group)| group);
            let group = groups.union_of(same, (parts, &mut room))?;
            match at.step {
                Step::Done => {
                    if at.takes.file {
                        push_within(file, group, &mut room)?;
                    }
                    if at.takes.dir {
                        push_within(dir, group, &mut room)?;
                    }
                }
                Step::Segments => push_within(&mut enclosed, (at.next, group), &mut room)?,
                Step::Glob => push_within(&mut plain, (state, group), &mut room)?,
            }
        }
        enclosed.sort_unstable();
        if !file.is_empty() {
            stepped.file = Some(groups.union(file, &mut room)?);
        }
        if !dir.is_empty() {
            stepped.dir = Some(groups.union(dir, &mut room)?);
        }
        let mut index = |entries: Steps, groups: &mut Groups<'_>| {
            if entries.is_empty() {
                return Some(None);
            }
            built
                .add(entries, (&self.states, &mut room), groups)
                .map(Some)
        };
        stepped.frame = index(plain, groups)?;
        stepped.scope = index(enclosed, groups)?;
        Some(stepped)
    }
}

const START: u32 = 0;
const ANYWHERE: u32 = 1;
const CHEAP: usize = 8;
const MERGE: usize = 4;
const BLOCK: u32 = 64;

#[derive(Clone, Copy, Default)]
struct Stepped {
    file: Option<u32>,
    dir: Option<u32>,
    frame: Option<u32>,
    scope: Option<u32>,
}

type Tree = (Vec<Node>, Vec<Vec<u32>>, Vec<u32>);

fn trie<'p>(paths: &'p [impl AsRef<str>], mut room: usize) -> Option<(Tree, usize)> {
    let start = room;
    let (mut nodes, mut children, mut files) = (Vec::new(), Vec::<Vec<u32>>::new(), Vec::new());
    let mut ids: HashMap<(u32, &'p str, bool), u32, FixedState> = HashMap::default();
    reserve_within(&mut files, paths.len(), &mut room)?;
    reserve_table_within(&mut ids, paths.len(), (&mut room, 0))?;
    push_within(
        &mut nodes,
        Node {
            parent: NONE,
            path: 0,
            end: 0,
            file: false,
        },
        &mut room,
    )?;
    push_within(&mut children, Vec::new(), &mut room)?;
    for (i, path) in paths.iter().enumerate() {
        let (mut at, mut end) = (0_u32, 0);
        let mut rest = Some(path.as_ref());
        while let Some(part) = rest {
            let (name, more) = part
                .split_once('/')
                .map_or((part, None), |(name, more)| (name, Some(more)));
            end += name.len();
            let key = (at, name, more.is_none());
            at = if let Some(&id) = ids.get(&key) {
                id
            } else {
                let (parent, _, file) = key;
                let id = narrow(nodes.len());
                push_within(children.get_mut(parent as usize)?, id, &mut room)?;
                push_within(&mut children, Vec::new(), &mut room)?;
                let node = Node {
                    parent,
                    path: narrow(i),
                    end: narrow(end),
                    file,
                };
                push_within(&mut nodes, node, &mut room)?;
                reserve_table_within(&mut ids, 1, (&mut room, 0))?;
                ids.insert(key, id);
                id
            };
            end += 1;
            rest = more;
        }
        files.push(at);
    }
    room += table_bytes(&ids);
    Some(((nodes, children, files), start - room))
}

struct Build<'t> {
    text: &'t str,
    states: Vec<State>,
    tokens: Vec<u32>,
    exits: Vec<(u32, u32)>,
    texts: HashMap<&'t str, (u32, u32, u32), FixedState>,
    globs: HashMap<(u32, u32), u32, FixedState>,
    regions: HashMap<(&'t str, u32), u32, FixedState>,
    scopes: HashMap<u32, u32, FixedState>,
    done: HashMap<Takes, u32, FixedState>,
}

struct Piece {
    tokens: Range<usize>,
    glob: Range<usize>,
    quiet: usize,
}

impl State {
    fn of(step: Step, glob: Range<usize>, next: u32, takes: Takes) -> Self {
        Self {
            step,
            glob: narrow(glob.start)..narrow(glob.end),
            text: NONE,
            next,
            first: NONE,
            tokens: 0..0,
            quiet: 0,
            cut: narrow(glob.end),
            takes,
            key: Key::None,
        }
    }
}

impl<'t> Build<'t> {
    fn new(text: &'t str, patterns: usize) -> Self {
        Self {
            text,
            states: Vec::with_capacity(patterns),
            tokens: Vec::new(),
            exits: Vec::new(),
            texts: HashMap::with_capacity_and_hasher(patterns, FixedState::default()),
            globs: HashMap::default(),
            regions: HashMap::default(),
            scopes: HashMap::default(),
            done: HashMap::default(),
        }
    }

    fn first_bytes(patterns: usize) -> usize {
        patterns * size_of::<State>() + slot_bytes(patterns, size_of::<(&str, (u32, u32, u32))>())
    }

    fn held(&self) -> usize {
        self.states.capacity() * size_of::<State>()
            + self.tokens.capacity() * size_of::<u32>()
            + self.exits.capacity() * size_of::<(u32, u32)>()
            + table_bytes(&self.texts)
            + table_bytes(&self.globs)
            + table_bytes(&self.regions)
            + table_bytes(&self.scopes)
            + table_bytes(&self.done)
    }

    fn most(&self, len: usize, parts: Option<(usize, usize, usize)>) -> usize {
        let Some((slashes, stars, wide)) = parts else {
            return list_growth(&self.states, 2)
                + map_growth(&self.texts, 1)
                + map_growth(&self.globs, 1)
                + map_growth(&self.done, 1);
        };
        let states = slashes + 2 + 4 * wide;
        list_growth(&self.states, states)
            + list_growth(&self.tokens, len)
            + list_growth(&self.exits, wide)
            + map_growth(&self.texts, states)
            + map_growth(&self.globs, states)
            + map_growth(&self.regions, slashes + 1)
            + map_growth(&self.scopes, states)
            + map_growth(&self.done, 1)
            + list_growth(&Vec::<usize>::new(), slashes)
            + list_growth(&Vec::<(Range<usize>, Run)>::new(), stars)
            + stars * size_of::<(Mark, u32)>()
    }

    fn add(&mut self, state: State) -> u32 {
        self.states.push(state);
        narrow(self.states.len() - 1)
    }

    fn done(&mut self, takes: Takes) -> u32 {
        if let Some(&id) = self.done.get(&takes) {
            return id;
        }
        let id = self.add(State::of(Step::Done, 0..0, NONE, takes));
        self.done.insert(takes, id);
        id
    }

    fn text_id(&mut self, range: Range<usize>) -> u32 {
        let name = self.text.get(range).unwrap_or_default();
        let fresh = narrow(self.texts.len());
        self.texts.entry(name).or_insert((fresh, NONE, NONE)).0
    }

    fn glob(&mut self, glob: Range<usize>, next: u32, takes: Takes) -> u32 {
        let id = narrow(self.states.len());
        let name = self.text.get(glob.clone()).unwrap_or_default();
        let fresh = narrow(self.texts.len());
        let &mut (text, first, state) = self.texts.entry(name).or_insert((fresh, next, id));
        let state = if first == next {
            state
        } else {
            *self.globs.entry((text, next)).or_insert(id)
        };
        if state != id {
            return state;
        }
        let mut at = State::of(Step::Glob, glob, next, takes);
        at.text = text;
        self.add(at)
    }

    fn scope(&mut self, next: u32) -> u32 {
        let Some(&State { step, takes, .. }) = self.states.get(next as usize) else {
            return next;
        };
        if step == Step::Segments {
            return next;
        }
        if let Some(&id) = self.scopes.get(&next) {
            return id;
        }
        let id = self.add(State::of(Step::Segments, 0..0, next, takes));
        self.scopes.insert(next, id);
        id
    }

    fn span(&mut self, piece: Piece, (next, takes): (u32, Takes), exits: &[(Mark, u32)]) -> u32 {
        let from = exits.partition_point(|((token, ..), _)| *token < piece.quiet);
        let mut exits = exits.get(from..).unwrap_or_default().iter();
        let Some(&((token, ref run, _), target)) = exits.next() else {
            return self.glob(piece.glob, next, takes);
        };
        let first = self.glob(piece.glob.start..run.start + 2, target, takes);
        let mut state = State::of(Step::Glob, piece.glob.clone(), next, takes);
        state.first = first;
        if let Some(((_, later, _), _)) = exits.next() {
            state.tokens = narrow(piece.tokens.start)..narrow(piece.tokens.end);
            state.quiet = narrow(token + 1 - piece.tokens.start);
            state.cut = narrow(later.start);
        } else {
            state.text = self.text_id(piece.glob);
        }
        self.add(state)
    }

    fn pattern(&mut self, core: Range<usize>, anchored: bool, takes: Takes) -> u32 {
        let done = self.done(takes);
        if !anchored {
            return self.glob(core, done, takes);
        }
        let (slashes, runs) = scan(self.text, core.clone());
        let (mut next, mut end, mut upto) = (done, core.end, runs.len());
        let starts = slashes.iter().rev().map(|&slash| slash + 1);
        for start in starts.chain([core.start]) {
            let before = runs.get(..upto).unwrap_or_default();
            let from = before.partition_point(|(run, _)| run.start < start);
            let inside = before.get(from..).unwrap_or_default();
            next = self.region(start..end, inside, next, (takes, end == core.end));
            (end, upto) = (start.saturating_sub(1), from);
        }
        next
    }

    fn region(
        &mut self,
        range: Range<usize>,
        runs: &[(Range<usize>, Run)],
        next: u32,
        (takes, last): (Takes, bool),
    ) -> u32 {
        let text = self.text.get(range.clone()).unwrap_or_default();
        if (last && text == "**") || runs.iter().all(|&(_, run)| run == Run::Star) {
            return self.glob(range, next, takes);
        }
        if let Some(&id) = self.regions.get(&(text, next)) {
            return id;
        }
        let base = self.tokens.len();
        let mut marks: Vec<(Mark, u32)> = Vec::with_capacity(runs.len());
        let mut runs = runs.iter().peekable();
        let mut at = range.start;
        while at < range.end {
            if let Some((run, kind)) = runs.next_if(|(run, _)| run.start == at) {
                let exit = narrow(self.exits.len());
                let token = match kind {
                    Run::Star => STAR << TAG,
                    Run::Any => (EAT << TAG) | exit,
                    Run::Segments => (SKIP << TAG) | exit,
                };
                if *kind != Run::Star {
                    self.exits.push((narrow(self.tokens.len()), NONE));
                    marks.push(((self.tokens.len(), run.clone(), *kind), NONE));
                }
                self.tokens.push(token);
                at = run.end;
                continue;
            }
            let Some(ch) = self
                .text
                .get(at..range.end)
                .and_then(|rest| rest.chars().next())
            else {
                break;
            };
            self.tokens.push(if ch == '?' {
                ONE << TAG
            } else {
                (CHAR << TAG) | u32::from(ch)
            });
            at += ch.len_utf8();
        }
        let end = self.tokens.len();
        for i in (0..marks.len()).rev() {
            let Some(((token, run, kind), _)) = marks.get(i).cloned() else {
                continue;
            };
            let piece = match kind {
                Run::Star => continue,
                Run::Any => Piece {
                    tokens: token..end,
                    glob: run.start..range.end,
                    quiet: token + 1,
                },
                Run::Segments => Piece {
                    tokens: token + 1..end,
                    glob: run.end..range.end,
                    quiet: token + 1,
                },
            };
            let after = self.span(piece, (next, takes), &marks);
            let target = self.scope(after);
            if let Some(exit) = self.tokens.get(token).map(|&t| t & PAYLOAD)
                && let Some(slot) = self.exits.get_mut(exit as usize)
            {
                slot.1 = target;
            }
            if let Some(mark) = marks.get_mut(i) {
                mark.1 = target;
            }
        }
        let start = match marks.first() {
            Some(&((_, ref run, Run::Segments), target)) if run.start == range.start => target,
            _ => {
                let piece = Piece {
                    tokens: base..end,
                    glob: range.clone(),
                    quiet: base,
                };
                self.span(piece, (next, takes), &marks)
            }
        };
        self.regions.insert((text, next), start);
        start
    }
}

fn marks(bytes: &[u8]) -> impl Iterator<Item = (usize, usize, Option<Run>)> + '_ {
    let mut i = 0;
    std::iter::from_fn(move || {
        let at = i + bytes
            .get(i..)?
            .iter()
            .position(|&b| b == b'*' || b == b'/')?;
        let (len, kind) = match (bytes.get(at), bytes.get(at + 1), bytes.get(at + 2)) {
            (Some(b'/'), ..) => (1, None),
            (_, Some(b'*'), Some(b'/')) => (3, Some(Run::Segments)),
            (_, Some(b'*'), _) => (2, Some(Run::Any)),
            _ => (1, Some(Run::Star)),
        };
        i = at + len;
        Some((at, len, kind))
    })
}

fn parts(core: &[u8]) -> (usize, usize, usize) {
    let (mut slashes, mut runs, mut wide) = (0, 0, 0);
    for (.., kind) in marks(core) {
        match kind {
            None => slashes += 1,
            Some(Run::Star) => runs += 1,
            Some(_) => {
                runs += 1;
                wide += 1;
            }
        }
    }
    (slashes, runs, wide)
}

fn list_bytes<T>(list: &Vec<T>) -> usize {
    list.capacity() * size_of::<T>()
}

fn grow<T>(list: &mut Vec<T>, more: usize, spare: &mut usize) -> Option<()> {
    let (need, old) = (list.len().checked_add(more)?, list.capacity());
    if need <= old {
        return Some(());
    }
    let target = need.max(2 * old).max(4);
    spare.checked_sub(target.checked_mul(size_of::<T>())?)?;
    list.reserve_exact(target - list.len());
    *spare = spare.checked_sub((list.capacity() - old) * size_of::<T>())?;
    Some(())
}

fn free<T>(list: Vec<T>, spare: &mut usize) {
    *spare += list_bytes(&list);
    drop(list);
}

fn boxed<T>(list: Vec<T>, spare: &mut usize) -> Option<Box<[T]>> {
    if list.len() < list.capacity() {
        spare.checked_sub(size_of_val(list.as_slice()))?;
    }
    *spare += (list.capacity() - list.len()) * size_of::<T>();
    Some(list.into_boxed_slice())
}

fn put<K: Eq + std::hash::Hash, V, S: std::hash::BuildHasher>(
    map: &mut HashMap<K, V, S>,
    (key, value): (K, V),
    spare: &mut usize,
) -> Option<()> {
    let old = table_bytes(map);
    spare.checked_sub(map_growth(map, 1))?;
    map.insert(key, value);
    *spare = spare.checked_sub(table_bytes(map).saturating_sub(old))?;
    Some(())
}

fn reserve_table_within<K: Eq + std::hash::Hash, V, S: std::hash::BuildHasher>(
    table: &mut HashMap<K, V, S>,
    more: usize,
    (room, full): (&mut usize, usize),
) -> Option<()> {
    let before = kept_bytes(table, full);
    room.checked_sub(kept_growth(table, more, full))?;
    table.reserve(more);
    *room = (*room + before).checked_sub(kept_bytes(table, full))?;
    Some(())
}

fn shrink_list_within<T>(list: &mut Vec<T>, capacity: usize, room: &mut usize) {
    let target = capacity.max(list.len());
    if target < list.capacity() && target * size_of::<T>() <= *room {
        let before = list_bytes(list);
        list.shrink_to(target);
        *room += before.saturating_sub(list_bytes(list));
    }
}

fn shrink_table_within<K: Eq + std::hash::Hash, V, S: std::hash::BuildHasher>(
    table: &mut HashMap<K, V, S>,
    capacity: usize,
    (room, full): (&mut usize, &mut usize),
) {
    let target = capacity.max(table.len());
    let slots = table.capacity().max(*full);
    if buckets(target) < buckets(slots) && slot_bytes(target, size_of::<(K, V)>()) <= *room {
        let before = kept_bytes(table, *full);
        table.shrink_to(target);
        *full = 0;
        *room += before.saturating_sub(table_bytes(table));
    }
}

fn free_lists<K: AsRef<[u32]>, V, S>(map: HashMap<K, V, S>, spare: &mut usize) {
    *spare += table_bytes(&map)
        + map
            .keys()
            .map(|key| size_of_val(key.as_ref()))
            .sum::<usize>();
    drop(map);
}

fn shrink_bytes<T>(list: &Vec<T>) -> usize {
    if list.len() < list.capacity() {
        size_of_val(list.as_slice())
    } else {
        0
    }
}

fn list_growth<T>(list: &Vec<T>, more: usize) -> usize {
    let (need, capacity) = (list.len() + more, list.capacity());
    let most = match need {
        need if need <= capacity => 0,
        need if need <= 2 * capacity => 2 * capacity,
        need => 3 * need.max(4),
    };
    most * size_of::<T>()
}

fn table_most(items: usize, entry: usize) -> usize {
    let before = match buckets(items) {
        0..=4 => 0,
        last => last / 2 * (entry + 1) + CONTROL_GROUP,
    };
    slot_bytes(items, entry) + before
}

fn map_growth<K, V, S>(table: &HashMap<K, V, S>, more: usize) -> usize {
    let (need, capacity) = (table.len() + more, table.capacity());
    let entry = size_of::<(K, V)>();
    match need {
        need if need <= capacity => 0,
        need if need <= 2 * capacity => slot_bytes(need.max(capacity + 1), entry),
        need => table_most(need, entry).saturating_sub(table_bytes(table)),
    }
}

fn scan(text: &str, core: Range<usize>) -> (Vec<usize>, Vec<(Range<usize>, Run)>) {
    let bytes = text.as_bytes().get(core.clone()).unwrap_or_default();
    let (mut slashes, mut runs): (Vec<usize>, Vec<(Range<usize>, Run)>) = (Vec::new(), Vec::new());
    for (i, len, kind) in marks(bytes) {
        let at = core.start + i;
        let Some(kind) = kind else {
            slashes.push(at);
            continue;
        };
        match runs.last_mut() {
            Some((run, before)) if run.end == at => {
                run.end = at + len;
                if !(*before == Run::Segments && kind == Run::Segments) {
                    *before = Run::Any;
                }
            }
            _ => runs.push((at..at + len, kind)),
        }
    }
    (slashes, runs)
}

fn choose_keys(
    text: &str,
    states: &mut [State],
    (held, limit): (usize, usize),
) -> Option<(Vec<usize>, Vec<usize>)> {
    let mut counts: HashMap<u64, u32, FixedState> = HashMap::default();
    let (mut options, mut owners, mut found) = (Vec::new(), Vec::new(), Vec::new());
    let mut widest = 0;
    for (i, at) in states.iter().enumerate() {
        if at.step != Step::Glob {
            continue;
        }
        let span = !at.tokens.is_empty();
        let glob = text
            .get(at.glob.start as usize..at.cut as usize)
            .unwrap_or_default();
        let cuts = memchr::memchr3_iter(b'*', b'?', b'/', glob.as_bytes()).count();
        let most = glob.len() / FRAGMENT + 2 * cuts + 3;
        widest = widest.max(cuts + 1);
        let spent = table_bytes(&counts)
            + list_bytes(&options)
            + list_bytes(&owners)
            + list_bytes(&found)
            + map_growth(&counts, most)
            + list_growth(&options, most)
            + list_growth(&owners, 1)
            + list_growth(&found, most);
        if held + spent > limit {
            return None;
        }
        options_of(glob, !span, &mut found);
        if span {
            found.retain(|&(kind, _)| kind == HOLDS);
        }
        let tag = if !span && !glob.contains('*') {
            narrow(glob.chars().count())
        } else {
            0
        };
        let from = options.len();
        for &(kind, part) in &found {
            let key = key_of(kind, part, tag);
            if found.len() > 1 {
                *counts.entry(key).or_default() += 1;
            }
            options.push((key, kind, part.len()));
        }
        owners.push((i, glob, span, from..options.len()));
    }
    let spent = table_bytes(&counts)
        + list_bytes(&options)
        + list_bytes(&owners)
        + list_bytes(&found)
        + 2 * list_growth(&Vec::<usize>::new(), owners.len())
        + 3 * widest * (size_of::<usize>() + size_of::<(Range<usize>, Run)>());
    if held + spent > limit {
        return None;
    }
    let (mut ends, mut holds) = (Vec::new(), Vec::new());
    for (i, glob, span, range) in owners {
        let best = match options.get(range).unwrap_or_default() {
            [one] => Some(one),
            some => some
                .iter()
                .min_by_key(|&&(key, kind, _)| (counts.get(&key), kind, key)),
        };
        match best {
            Some(&(_, ENDS, len)) => ends.push(len),
            Some(&(_, HOLDS, len)) => holds.push(len),
            _ => {}
        }
        let key = match best {
            Some(&(key, ..)) => Key::Keyed(key),
            None if span => Key::Checked(narrow(
                glob.chars().filter(|&c| c != '*' && c != '/').count(),
            )),
            None => {
                let (_, runs) = scan(glob, 0..glob.len());
                let widens = runs.iter().any(|&(_, run)| run != Run::Segments);
                Key::Loose(narrow(glob.matches('?').count()), widens)
            }
        };
        if let Some(at) = states.get_mut(i) {
            at.key = key;
        }
    }
    for lengths in [&mut ends, &mut holds] {
        lengths.sort_unstable();
        lengths.dedup();
    }
    Some((ends, holds))
}

fn options_of<'g>(glob: &'g str, whole: bool, out: &mut Vec<(u8, &'g [u8])>) {
    out.clear();
    let bytes = glob.as_bytes();
    let tail = glob
        .rsplit(['*', '?', '/'])
        .next()
        .unwrap_or_default()
        .as_bytes();
    if whole && tail.len() == bytes.len() {
        out.push((LAST, bytes));
        return;
    }
    if !tail.is_empty() {
        out.push((
            ENDS,
            tail.get(tail.len().saturating_sub(FRAGMENT)..)
                .unwrap_or_default(),
        ));
    }
    for run in glob
        .split(['*', '?', '/'])
        .map(str::as_bytes)
        .filter(|run| !run.is_empty())
    {
        let len = run.len().min(FRAGMENT);
        let last = run.get(run.len() - len..);
        out.extend(
            run.windows(len)
                .step_by(FRAGMENT)
                .chain(last)
                .map(|window| (HOLDS, window)),
        );
    }
    out.sort_unstable();
    out.dedup();
}

impl Walk<'_> {
    fn hits_of(&self, node: usize) -> &[u32] {
        run(&self.hits, &self.hit_ends, node)
    }

    fn members<'s>(
        &'s self,
        group: u32,
        sets: &'s HashMap<u32, Box<[u32]>, FixedState>,
    ) -> &'s [u32] {
        match self.groups.get(group) {
            Some(Group::Head(head)) => std::slice::from_ref(head),
            Some(Group::Heads(heads)) => heads,
            Some(Group::Union(_)) => sets.get(&group).map_or(&[], |set| set),
            None => &[],
        }
    }

    fn fill(
        &self,
        group: u32,
        sets: &mut HashMap<u32, Box<[u32]>, FixedState>,
        spare: &mut usize,
    ) -> Option<()> {
        let mut stack = Vec::new();
        grow(&mut stack, 1, spare)?;
        stack.push((group, false));
        while let Some((at, ready)) = stack.pop() {
            if sets.contains_key(&at) {
                continue;
            }
            let Group::Union(parts) = self.groups.get(at)? else {
                continue;
            };
            if !ready {
                grow(&mut stack, parts.len() + 1, spare)?;
                stack.push((at, true));
                stack.extend(
                    parts
                        .iter()
                        .filter(|part| !sets.contains_key(part))
                        .map(|&part| (part, false)),
                );
                continue;
            }
            let mut all = Vec::new();
            let count = parts.iter().map(|&part| self.members(part, sets).len());
            grow(&mut all, count.sum(), spare)?;
            for &part in parts {
                all.extend_from_slice(self.members(part, sets));
            }
            all.sort_unstable();
            all.dedup();
            let all = boxed(all, spare)?;
            put(sets, (at, all), spare)?;
        }
        free(stack, spare);
        Some(())
    }

    fn best(
        &self,
        group: u32,
        memo: &mut HashMap<u32, Option<usize>, FixedState>,
        head: &mut impl FnMut(u32) -> Option<usize>,
    ) -> Option<usize> {
        let mut stack = vec![(group, false)];
        while let Some((at, ready)) = stack.pop() {
            if memo.contains_key(&at) {
                continue;
            }
            let value = match self.groups.get(at) {
                None => None,
                Some(Group::Head(one)) => head(*one),
                Some(Group::Heads(heads)) => heads.iter().filter_map(|&h| head(h)).max(),
                Some(Group::Union(parts)) if ready => parts
                    .iter()
                    .filter_map(|part| memo.get(part).copied().flatten())
                    .max(),
                Some(Group::Union(parts)) => {
                    stack.push((at, true));
                    stack.extend(
                        parts
                            .iter()
                            .filter(|part| !memo.contains_key(part))
                            .map(|&part| (part, false)),
                    );
                    continue;
                }
            };
            memo.insert(at, value);
        }
        memo.get(&group).copied().flatten()
    }

    fn lists<'c>(
        &self,
        classes_of: impl Fn(u32) -> &'c [u32],
        spare: &mut usize,
    ) -> Option<(Vec<u32>, Vec<u32>, Vec<u32>)> {
        let (mut items, mut ends) = (Vec::new(), Vec::new());
        let mut interned: HashMap<Box<[u32]>, u32, FixedState> = HashMap::default();
        let mut memo: HashMap<Box<[u32]>, u32, FixedState> = HashMap::default();
        *spare = spare.checked_sub(self.parent.len() * size_of::<u32>())?;
        let mut acc = vec![NONE; self.parent.len()];
        let (mut key, mut list) = (Vec::new(), Vec::new());
        for node in 1..self.parent.len() {
            let before = self
                .parent
                .get(node)
                .and_then(|&parent| acc.get(parent as usize))
                .copied()
                .unwrap_or(NONE);
            let hits = self.hits_of(node);
            let id = if hits.is_empty() {
                before
            } else {
                key.clear();
                grow(&mut key, hits.len() + 1, spare)?;
                key.push(before);
                key.extend_from_slice(hits);
                if let Some(&id) = memo.get(key.as_slice()) {
                    id
                } else {
                    list.clear();
                    let earlier = if before == NONE {
                        &[][..]
                    } else {
                        run(&items, &ends, before as usize)
                    };
                    let count = hits.iter().map(|&group| classes_of(group).len());
                    grow(&mut list, earlier.len() + count.sum::<usize>(), spare)?;
                    list.extend_from_slice(earlier);
                    for &group in hits {
                        list.extend_from_slice(classes_of(group));
                    }
                    list.sort_unstable();
                    list.dedup();
                    let id = if list.is_empty() {
                        NONE
                    } else if let Some(&id) = interned.get(list.as_slice()) {
                        id
                    } else {
                        grow(&mut items, list.len(), spare)?;
                        grow(&mut ends, 1, spare)?;
                        items.extend_from_slice(&list);
                        ends.push(narrow(items.len()));
                        let id = narrow(ends.len() - 1);
                        *spare = spare.checked_sub(size_of_val(list.as_slice()))?;
                        put(&mut interned, (list.as_slice().into(), id), spare)?;
                        id
                    };
                    if list.len() > CHEAP {
                        *spare = spare.checked_sub(size_of_val(key.as_slice()))?;
                        put(&mut memo, (key.as_slice().into(), id), spare)?;
                    }
                    id
                }
            };
            if let Some(at) = acc.get_mut(node) {
                *at = id;
            }
        }
        free(key, spare);
        free(list, spare);
        free_lists(interned, spare);
        free_lists(memo, spare);
        *spare = spare.checked_sub(self.files.len() * size_of::<u32>())?;
        let mut of_files = Vec::with_capacity(self.files.len());
        of_files.extend(
            self.files
                .iter()
                .map(|&file| acc.get(file as usize).copied().unwrap_or(NONE)),
        );
        free(acc, spare);
        Some((items, ends, of_files))
    }
}

fn reach_of(pattern: &str, plain: bool) -> Option<u64> {
    let bytes = pattern.as_bytes();
    let start = bytes.iter().position(|&b| b != b'/')?;
    let end = bytes.iter().rposition(|&b| b != b'/')? + 1;
    let core = bytes.get(start..end)?;
    let wild = if plain {
        None
    } else {
        memchr::memchr2(b'*', b'?', core)
    };
    if start == 0 && memchr::memchr(b'/', core).is_none() {
        return wild.is_none().then(|| reach_key(NAME, core));
    }
    let literal = match wild {
        None => core.len(),
        Some(at) => memchr::memrchr(b'/', core.get(..at)?)?,
    };
    Some(reach_key(ROOT, core.get(..literal)?))
}

fn reach_key(kind: u8, part: &[u8]) -> u64 {
    FixedState::default().hash_one((kind, part))
}

fn newest_copies(text: &str) -> Vec<bool> {
    let mut newest: HashMap<&str, usize, FixedState> = HashMap::default();
    let mut spans = 0;
    for (i, (_, raw, _)) in codeowners::spans(text).enumerate() {
        newest.insert(text.get(raw).unwrap_or_default(), i);
        spans = i + 1;
    }
    let mut kept = vec![false; spans];
    for i in newest.into_values() {
        if let Some(keep) = kept.get_mut(i) {
            *keep = true;
        }
    }
    kept
}

fn narrow(n: usize) -> u32 {
    u32::try_from(n).unwrap_or(u32::MAX)
}

fn wide(range: &Range<u32>) -> Range<usize> {
    range.start as usize..range.end as usize
}

fn key_of(kind: u8, part: &[u8], chars: u32) -> u64 {
    FixedState::default().hash_one((kind, part, chars))
}

impl PushMemo {
    pub(crate) fn of(change: &RefChange) -> PushMemo {
        PushMemo {
            push: BasePush::of(change),
            ..PushMemo::default()
        }
    }

    pub(crate) fn is_ancestor(
        &mut self,
        tx: &Tx,
        git: &Git,
        repo: i64,
        (ancestor, of): (ObjectId, ObjectId),
    ) -> Result<bool, GitError> {
        self.histories
            .entry((repo, of))
            .or_insert_with(|| Ancestry::new(repo, of))
            .contains(tx, git, ancestor)
    }

    fn blob(
        &mut self,
        tx: &Tx,
        git: &Git,
        repo: i64,
        base: ObjectId,
    ) -> Result<Option<ObjectId>, ApiError> {
        if self.at != Some((repo, base)) {
            self.blob = codeowners::blob_at(tx, git, repo, base)?.map(|(_, blob)| blob);
            self.at = Some((repo, base));
        }
        Ok(self.blob)
    }

    fn rules(
        &mut self,
        tx: &Tx,
        git: &Git,
        repo: i64,
        blob: ObjectId,
    ) -> Result<Arc<Rules>, ApiError> {
        if let Some((read, rules)) = &self.rules
            && *read == blob
        {
            return Ok(rules.clone());
        }
        let kept = tx
            .table::<MergeStates>()
            .referring(blob_key(blob))
            .find_map(|f| {
                (f.owners.parsed() == Some(blob))
                    .then(|| f.owners.rules.clone())
                    .flatten()
            });
        let rules = match kept {
            Some(rules) => rules,
            None => Arc::new(Rules::of(codeowners::text_of(tx, git, repo, blob)?, LIMITS)),
        };
        self.room = rules.all.len() / 2;
        self.rules = Some((blob, rules.clone()));
        Ok(rules)
    }
}

pub(crate) fn record(tx: &mut TxMut<'_>, git: &Git, issue: &Issue) -> Result<(), ApiError> {
    record_with(tx, git, issue, &mut PushMemo::default())
}

pub(crate) fn record_with(
    tx: &mut TxMut<'_>,
    git: &Git,
    issue: &Issue,
    memo: &mut PushMemo,
) -> Result<(), ApiError> {
    let Some(p) = issue.pull.as_ref() else {
        return Ok(());
    };
    let old = tx.table::<MergeStates>().get(issue.id).cloned();
    let kept = old.as_ref().map_or_default(|f| f.owners.clone());
    let facts = match issue.state {
        IssueState::Open => {
            let base = base_tip(git, tx, p)?;
            let head: ObjectId = p.head.sha.parse()?;
            let merge = reviewing::test_merge_of(tx, git, p, old.as_ref().and_then(|f| f.merge))?;
            MergeFacts {
                issue_id: issue.id,
                repo_id: issue.repo_id,
                behind: p.mergeable == Some(true)
                    && !git.is_ancestor(tx, issue.repo_id, base, head)?,
                test_merge: reviewing::current_test_merge(tx, git, (p, base, head), merge, memo)?,
                merge,
                closed: None,
                owners: owners(git, tx, issue.repo_id, (base, head), memo, kept)?,
            }
        }
        IssueState::Closed => {
            let behind = old.as_ref().is_some_and(|f| f.behind);
            let test_merge = old.as_ref().and_then(|f| f.test_merge);
            MergeFacts {
                issue_id: issue.id,
                repo_id: issue.repo_id,
                behind,
                test_merge,
                merge: old.as_ref().and_then(|f| f.merge),
                closed: Some(
                    old.as_ref()
                        .and_then(|f| f.closed)
                        .unwrap_or_else(|| open_state(tx, issue, p, (behind, test_merge))),
                ),
                owners: kept.closed(tx, issue.repo_id),
            }
        }
    };
    if old.as_deref() != Some(&facts) {
        tx.table_mut::<MergeStates>().replace(facts)?;
    }
    Ok(())
}

fn base_tip(git: &Git, tx: &Tx, p: &Pull) -> Result<ObjectId, ApiError> {
    match crate::state::live_tip(git, tx, &p.base)? {
        Some(tip) => Ok(tip),
        None => Ok(p.base.sha.parse()?),
    }
}

fn owners(
    git: &Git,
    tx: &Tx,
    repo: i64,
    at: (ObjectId, ObjectId),
    memo: &mut PushMemo,
    kept: Owners,
) -> Result<Owners, ApiError> {
    let Some(blob) = memo.blob(tx, git, repo, at.0)? else {
        return Ok(Owners::default());
    };
    if kept.at == Some(at) {
        return Ok(kept);
    }
    if kept.read.is_some_and(|(read, _)| read == blob)
        && let Some((before, push)) = kept.at.zip(memo.push.as_mut())
        && push.moved(repo, before, at)
        && push.keeps_merge_base(tx, git, at.1)?
    {
        return Ok(Owners {
            at: Some(at),
            ..kept
        });
    }
    let paths = match git.changed_paths(tx, repo, at.0, at.1) {
        Ok(paths) => paths,
        Err(GitError::NotFound) => Vec::new(),
        Err(e) => return Err(e.into()),
    };
    let mut digest = Sha256::new();
    for path in &paths {
        digest.update(path.as_bytes());
        digest.update([0]);
    }
    let read = Some((blob, digest.finalize().into()));
    if kept.read == read {
        return Ok(Owners {
            at: Some(at),
            ..kept
        });
    }
    let rules = memo.rules(tx, git, repo, blob)?;
    let limits = (OWNER_INDEX_BYTES, WALK_BYTES);
    let index = OwnerIndex::of(&rules, paths, limits, &mut memo.room);
    Ok(Owners {
        at: Some(at),
        read,
        rules: Some(rules),
        index: Arc::new(index),
    })
}

fn open_state(
    tx: &Tx,
    issue: &Issue,
    p: &Pull,
    (behind, test_merge): (bool, Option<ObjectId>),
) -> &'static str {
    match p.mergeable {
        None => return "unknown",
        Some(false) => return "dirty",
        Some(true) => {}
    }
    let Some(repo) = p.base.repo_id.and_then(|id| tx.table::<Repos>().get(id)) else {
        return "clean";
    };
    let rules = branch_rules::rules(tx, None, repo, &p.base.ref_name, true);
    let required = RequiredChecks::of(&rules);
    if required.strict && behind {
        return "behind";
    }
    let Ok(head) = p.head.sha.parse() else {
        return "unknown";
    };
    let via = Via::Pull {
        head,
        test_merge,
        method: MergeMethod::Merge,
    };
    if !required.unmet(tx, repo.id, &via.tested(head)).is_empty()
        || !reviewing::blocks(tx, issue, p, &rules).is_empty()
    {
        "blocked"
    } else if CheckResults::of(tx, repo.id, &p.head.sha).all_pass() {
        "clean"
    } else {
        "unstable"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn whole(rules: &Rules) -> &View {
        rules
            .whole()
            .expect("the matcher of all rules fits its limit")
    }

    fn view(rules: &Rules, found: &[u32]) -> View {
        View::of(rules, &found.to_vec()).expect("the matcher of the rules fits its limit")
    }

    fn covering(rules: &Rules, paths: &[&str]) -> Vec<Vec<usize>> {
        let all = covering_by(rules, whole(rules), paths);
        let fresh = Rules::of(rules.text.clone(), (rules.budget, COPY_LINES, rules.limit));
        let mut unbounded = usize::MAX;
        let Some(found) = fresh.reachable(paths, &mut unbounded) else {
            panic!("no reachable rules without a room");
        };
        assert_eq!(covering_by(&fresh, &view(&fresh, &found), paths), all);
        all
    }

    fn covering_by(rules: &Rules, view: &View, paths: &[&str]) -> Vec<Vec<usize>> {
        let walk = view
            .matcher
            .walk(&rules.text, paths, usize::MAX)
            .expect("a walk without a budget ends");
        let mut sets = HashMap::default();
        let mut spare = usize::MAX;
        let mut found = Vec::new();
        for &file in &walk.files {
            let mut lines = Vec::new();
            let mut node = file;
            while node != NONE {
                for &group in walk.hits_of(node as usize) {
                    walk.fill(group, &mut sets, &mut spare)
                        .expect("a test index has no limit");
                    let ids = walk.members(group, &sets);
                    lines.extend(
                        ids.iter()
                            .flat_map(|&id| view.copies_of(id))
                            .map(|&i| i as usize),
                    );
                }
                node = walk.parent[node as usize];
            }
            lines.sort_unstable();
            lines.dedup();
            found.push(lines);
        }
        found
    }

    fn joined(parts: &[&str], depth: usize) -> Vec<String> {
        let mut layer: Vec<String> = parts.iter().map(|&part| part.to_owned()).collect();
        let mut all = layer.clone();
        for _ in 1..depth {
            layer = layer
                .iter()
                .flat_map(|before| parts.iter().map(move |part| format!("{before}/{part}")))
                .collect();
            all.extend_from_slice(&layer);
        }
        all
    }

    fn assert_covering(patterns: &[String], paths: &[&str]) {
        let text = patterns
            .iter()
            .enumerate()
            .fold(String::new(), |text, (i, p)| text + &format!("{p} @o{i}\n"));
        let rules = Rules::of(text.clone(), LIMITS);
        let want: Vec<Vec<usize>> = paths
            .iter()
            .map(|path| {
                (0..patterns.len())
                    .filter(|&i| codeowners::covers(&patterns[i], path))
                    .collect()
            })
            .collect();
        assert_eq!(covering(&rules, paths), want);
        for (path, want) in paths.iter().zip(&want) {
            assert_eq!(&covering(&rules, &[path])[0], want, "{path}");
        }
        let paths: Vec<String> = paths.iter().map(|&path| path.to_owned()).collect();
        let even: Vec<String> = (0..patterns.len())
            .step_by(2)
            .map(|i| format!("o{i}"))
            .collect();
        let even: Vec<&str> = even.iter().map(String::as_str).collect();
        for who in [Writers(&["*"]), Writers(&even)] {
            let want = last_valid_owners(&text, &paths, &who);
            assert_eq!(index_groups(&rules, &paths, &who), [want.clone(), want]);
        }
    }

    #[test]
    fn the_rule_index_finds_every_rule_whose_pattern_covers_a_path() {
        // Given rules of each reach, also with wildcards first, a `**/` that can match no
        // directory, names of more than one byte and literal parts longer than the fragment
        // that the index keys them by, one of them cut inside a character, and wildcard rules
        // that share the end of their text or a literal segment, also after a `**/` that joins
        // its segment to the text before it, alone or followed by more `**/` or by a slash,
        // rules whose `**` inside a segment spans directories, also two or three times in one
        // segment, rules that share the rest of their pattern after a directory, and patterns
        // that repeat with other owners
        let patterns = [
            "**/pay-service/",
            "**/bill-service/",
            "*/components/button/**",
            "*/components/card/**",
            "*payments-service",
            "*billings-service",
            "*xxxxxxxxxxxx*t1*",
            "*xxxxxxxxxxxx*t2*",
            "*a/**/b?",
            "foo**/bar",
            "foo**/**/bar",
            "*migrations*",
            "**/migrations",
            "*ééééé",
            "**/ééééé/*",
            "*",
            "*.js",
            "**/docs/*",
            "*test*",
            "/a?c/",
            "**/logs",
            "src/apps/",
            "apps",
            "*.é",
            "**/é/x",
            "x?/",
            "?*",
            "a*b",
            "**/area-1/",
            "/",
            "*",
            "*.js",
            "**/docs/*",
            "*test*",
            "src/apps/",
            "*",
            "/build/logs/",
            "docs/*",
            "apps/",
            "/docs/",
            "/scripts/ci.sh",
            "src/apps/main.go",
            "logs",
            "docs/*/",
            "a*/",
            "*.d/",
            "***/y",
            "?",
            "**/*",
            "ab**/c",
            "/a**",
            "x/**b/c",
            "**x/c",
            "a****/c",
            "***/c",
            "a/**/b",
            "a/**/**/b",
            "/**",
            "**",
            "a/**",
            "a/**/",
            "a/**/*",
            "**/x/**/y",
            "/g1/*",
            "/g2/*",
            "/g1/*/",
            "src/*/f.txt",
            "/src/area-1*/f.txt",
            "/x/docs/**",
            "a**/?b",
            "/p**/a?",
            "a**b/c",
            "**x**/y",
            "a**//b",
            "x**y**z",
            "?**/b",
            "a*/**/b",
            "a**/*",
            "/b**",
            "q**/**r/y",
            "/é**é/x",
            "a**b**c**d",
            "?**/x**/y",
            "*a**/b**c",
            "**/a**b/**c",
            "/**x**y",
        ]
        .map(str::to_owned);
        let paths = [
            "src/apps/main.js",
            "docs/a.md",
            "x/docs/b/c.md",
            "unit_test/x",
            "abc/d",
            "deep/logs",
            "logs/x",
            "é/x",
            "a/é/x",
            "file.é",
            "x1/z",
            "a/x/b",
            "q",
            "test",
            "area-1/f",
            "src/area-1/f.txt",
            "src/area-10/f.txt",
            "db/migrations/1.sql",
            "migrations",
            "x/aééééé",
            "ééééé/y",
            "ééééé",
            "src/pay-service/f.txt",
            "src/bill-service/f.txt",
            "src/other-service/f.txt",
            "ui/components/button/a.js",
            "ui/components/card",
            "ui/components/other/a.js",
            "x/my-payments-service",
            "x/billings-service/y",
            "payments/x-service",
            "dir/axxxxxxxxxxxxt1z",
            "dir/xxxxxxxxxxxxxt2",
            "dir/xxxxxxxxxxxxxt3",
            "xa/b1",
            "xa/c/b2",
            "foobar",
            "foo/x/bar",
            "abc",
            "ab/c",
            "ab/x/c",
            "a",
            "ab",
            "a/b/c",
            "a/x/y/b",
            "a/b",
            "x/b/c",
            "x/ab/c",
            "xx/c",
            "q/x/r/y",
            "x/y",
            "g1/f",
            "g1/d/f",
            "g2/f",
            "g3/f",
            "x/docs/a/b",
            "build/logs/x",
            "scripts/ci.sh",
            "src/apps/main.go",
            "docs",
            "b.d/x",
            "z/y",
            "a/xb",
            "ax/y/zb",
            "pa/x/ab",
            "p/a1",
            "aqb/c",
            "a/q/b/c",
            "zx/q/y",
            "xyz",
            "x/a/y/b/z",
            "xy/z",
            "b/q/r",
            "q/r/y",
            "qr/y",
            "éa/bé/x",
            "éé/x",
            "abcd",
            "ab/x/cd",
            "ax/b/yc/zd",
            "q/x/y",
            "qx/y",
            "q/z/xw/y",
            "ya/b/c",
            "za/bc",
            "p/qx/r/sy",
            "xy",
            "q/a/b/c",
        ];

        // When the index finds the rules of the paths, all together and one at a time, and
        // the owners of each path
        // Then they are the rules whose pattern covers each path, and the owners of the last
        // valid one
        assert_covering(&patterns, &paths);
    }

    #[test]
    fn the_rule_index_agrees_with_each_pattern_of_short_segments() {
        // Given every pattern of up to three segments made from literals, wildcards and `**`,
        // with and without a leading and a trailing slash
        let parts = [
            "a", "b", "*", "?", "**", "a*", "*b", "?a", "a**", "**b", "a**b", "?**",
        ];
        let patterns: Vec<String> = joined(&parts, 3)
            .iter()
            .flat_map(|core| {
                [
                    core.clone(),
                    format!("/{core}"),
                    format!("{core}/"),
                    format!("/{core}/"),
                ]
            })
            .collect();
        let paths = joined(&["a", "b", "ab", "ba", "aab"], 3);
        let paths: Vec<&str> = paths.iter().map(String::as_str).collect();

        // When the index finds the rules of each path
        // Then they are the rules whose pattern covers it
        assert_covering(&patterns, &paths);
    }

    #[test]
    fn a_segment_of_many_spans_covers_the_paths_that_fill_each_span() {
        // Given a rule of one segment that puts 100000 times `a**/` before `b`, where each
        // `**/` takes nothing or the rest of a name and a slash, read without a matcher limit,
        // and paths that give it 100000 times `a` in one name or over two names, or one `a`
        // less
        let rules = Rules::of(
            format!("/{}b @o\n", "a**/".repeat(100_000)),
            (WALK_BYTES, COPY_LINES, usize::MAX),
        );
        let whole = format!("{}b", "a".repeat(100_000));
        let split = format!("a/{}b", "a".repeat(99_999));
        let short = format!("{}b", "a".repeat(99_999));

        // When the index finds the rules of the paths
        let found = covering(&rules, &[&whole, &split, &short]);

        // Then the rule covers the paths that give every `a`
        assert_eq!(found, [vec![0], vec![0], vec![]]);
    }

    #[test]
    fn a_text_of_copies_of_one_line_between_blank_lines_and_comments_holds_one_rule() {
        // Given a text of 300000 copies of one line, each followed by a blank line and a
        // comment
        let text = "* @a\n\n#\n".repeat(300_000);

        // When its rules are read
        let rules = Rules::of(text, LIMITS);

        // Then the rules hold the last copy of the line, and room for a few rules at most
        let numbers: Vec<usize> = (0..rules.all.len())
            .filter_map(|i| rules.line(i).map(|line| line.number))
            .collect();
        assert_eq!(numbers, [899_998]);
        let room = rules.all.capacity()
            + rules.reach.first.capacity()
            + rules.reach.next.capacity()
            + rules.reach.loose.capacity();
        assert!(room < 16, "room for {room} rules");
    }

    #[test]
    fn only_the_last_copy_of_a_line_stays_in_the_index() {
        // Given copies of one line, beside a line of its pattern with other owners and a line
        // of another pattern
        let rules = Rules::of("* @a\n* @b\n* @a\ndocs/ @c\n* @a\n".to_owned(), LIMITS);

        // When the index finds the rules of a path that every pattern covers
        let lines: Vec<usize> = covering(&rules, &["docs/x.md"])[0]
            .iter()
            .filter_map(|&i| rules.line(i).map(|line| line.number))
            .collect();

        // Then it holds the last copy of the line and the other lines
        assert_eq!(lines, [2, 4, 5]);
    }

    struct Writers<'w>(&'w [&'w str]);

    impl Writers<'_> {
        fn have(&self, name: &str) -> bool {
            self.0.iter().any(|&writer| writer == "*" || writer == name)
        }
    }

    impl codeowners::Owners for Writers<'_> {
        fn user_can_write(&self, login: &str) -> bool {
            self.have(login)
        }
        fn team_can_write(&self, org: &str, slug: &str) -> bool {
            self.have(&format!("{org}/{slug}"))
        }
        fn email_can_write(&self, email: &str) -> bool {
            self.have(email)
        }
    }

    fn last_valid_owners(text: &str, paths: &[String], who: &Writers<'_>) -> Vec<Vec<String>> {
        let valid = codeowners::valid_lines(text, who);
        let mut groups: Vec<Vec<String>> = Vec::new();
        for path in paths {
            let Some(line) = valid
                .iter()
                .rev()
                .find(|line| codeowners::covers(line.pattern.1, path))
            else {
                continue;
            };
            let group: Vec<String> = line.owners.iter().map(|&(_, o)| o.to_owned()).collect();
            if !group.is_empty() && !groups.contains(&group) {
                groups.push(group);
            }
        }
        groups
    }

    fn whole_index(rules: &Rules, paths: &[String], limits: (usize, usize)) -> Option<Classes> {
        Classes::by(rules, rules.whole()?, paths, limits)
    }

    fn index_groups(rules: &Rules, paths: &[String], who: &Writers<'_>) -> [Vec<Vec<String>>; 2] {
        let limits = (OWNER_INDEX_BYTES, WALK_BYTES);
        let Some(classes) = whole_index(rules, paths, limits) else {
            panic!("the index passed its limit");
        };
        let groups = classes.groups(who);
        let fresh = Rules::of(rules.text.clone(), (rules.budget, COPY_LINES, rules.limit));
        let mut unbounded = usize::MAX;
        let Some(found) = fresh.reachable(paths, &mut unbounded) else {
            panic!("no reachable rules without a room");
        };
        let view = view(&fresh, &found);
        for reached in [
            Classes::by(&fresh, &view, paths, limits),
            Classes::direct(&fresh, &found, paths, OWNER_INDEX_BYTES),
        ] {
            assert_eq!(
                reached.map(|reached| reached.groups(who)),
                Some(groups.clone())
            );
        }
        assert!(fresh.whole.get().is_none());
        if !groups.is_empty() {
            assert!(Classes::direct(&fresh, &found, paths, 0).is_none());
        }
        assert!(whole_index(rules, paths, (0, WALK_BYTES)).is_none());
        assert!(whole_index(rules, paths, (OWNER_INDEX_BYTES, 0)).is_none());
        let split: Box<[Box<str>]> = paths.iter().map(|path| path.as_str().into()).collect();
        let paths = OwnerIndex::Paths(split, PartIndex::default());
        let split = paths.groups(Some(rules), who, 0);
        let whole = paths.groups(Some(rules), who, WALK_BYTES);
        assert_eq!(split, whole);
        [classes.groups(who), whole]
    }

    #[test]
    fn each_file_takes_the_owners_of_the_last_rule_that_is_valid_when_it_is_read() {
        // Given rules with a line of no owners, a bad pattern, a copy of a line, a pattern
        // whose last line names an unknown owner and lines that name owners who may lose
        // write access, or rules where the only valid rule of the first file also covers
        // later files that each have a valid rule of their own, or where one later file
        // shares one rule of the first file and the next file shares the other
        let mixed = (
            "* @carol\n/src/ @acme/owners\ndocs/ @bob\ndocs/ @nobody\n*.md @dave\n[ab]/ @carol\n\
             /src/legacy/\nsrc/api/ @erin @bob\nsrc/api/ @erin @bob\nlib/ @bob\n",
            &[
                "README.md",
                "a/b.txt",
                "docs/guide.md",
                "docs/x.txt",
                "lib/y.rs",
                "src/a.rs",
                "src/api/x.rs",
                "src/legacy/old.rs",
            ][..],
        );
        let shared_later = (
            "* @carol\n/x/ @nobody\n/x/1 @nobody\n/x/2 @bob\n/y @dave\n",
            &["x/1", "x/2", "y"][..],
        );
        let split_before = ("b @dave\n/a/ @bob\n", &["a/b", "a/c", "d/b"][..]);
        for (text, paths) in [mixed, shared_later, split_before] {
            let rules = Rules::of(text.to_owned(), LIMITS);
            let paths: Vec<String> = paths.iter().map(|&path| path.to_owned()).collect();
            for writers in [
                &["carol", "acme/owners", "bob", "dave", "erin"][..],
                &["carol", "bob"],
                &["dave"],
                &[],
            ] {
                // When the owners are read while these owners can write, from the index of
                // rule classes and from the paths beyond its limit
                let who = Writers(writers);
                let read = index_groups(&rules, &paths, &who);

                // Then each file has the owners of its last covering line without an error
                let want = last_valid_owners(text, &paths, &who);
                assert_eq!(read, [want.clone(), want], "{text}: {writers:?}");
            }
        }
    }

    #[test]
    fn rules_that_every_changed_file_shares_are_held_once_before_or_after_their_own() {
        // Given 256 patterns that each cover every file and name an owner of their own, and
        // 200 files that each have a rule of their own, after or before the shared rules
        let masks = (0..256_u32).map(|bits| {
            let mask: String = (0..8)
                .map(|bit| if bits >> bit & 1 == 1 { '?' } else { 'x' })
                .collect();
            mask + "*"
        });
        let shared = masks.enumerate().fold(String::new(), |text, (k, mask)| {
            text + &format!("{mask} @s{k}\n")
        });
        let paths: Vec<String> = (0..200)
            .map(|n| format!("{}{n}.txt", "x".repeat(8)))
            .collect();
        let own = paths
            .iter()
            .enumerate()
            .fold(String::new(), |text, (n, path)| {
                text + &format!("/{path} @o{n}\n")
            });
        let room = 256 * (256 + paths.len());
        for text in [format!("{shared}{own}"), format!("{own}{shared}")] {
            // When the index of the changed files is built in a room of 256 bytes for each
            // rule, which holds the owners of each rule a few times, but not a chain of the
            // shared rules for each file, which takes 400 KB
            let rules = Rules::of(text.clone(), LIMITS);
            let Some(classes) = whole_index(&rules, &paths, (room, WALK_BYTES)) else {
                panic!("the index passed its limit");
            };

            // Then it holds each shared rule once rather than once for each file, and reads
            // the owners of the last rule of each file
            assert!(classes.chains.len() <= 256 + paths.len());
            assert!(classes.lists.len() <= 2 * paths.len());
            let who = Writers(&["*"]);
            assert_eq!(classes.groups(&who), last_valid_owners(&text, &paths, &who));
        }
    }

    #[test]
    fn sibling_directories_that_one_wide_glob_covers_share_the_rules_it_leads_to() {
        // Given 4096 rules `/p*/qN` and a rule `/pM/own` for each of 256 sibling directories,
        // where one copy of the 4096 rules for each directory needs more than the walk room
        let wide = (0..4096).fold(String::new(), |text, n| text + &format!("/p*/q{n} @w{n}\n"));
        let own = (0..256).fold(String::new(), |text, m| {
            text + &format!("/p{m}/own @o{m}\n")
        });
        let text = format!("{wide}{own}");
        let rules = Rules::of(text.clone(), LIMITS);
        let paths: Vec<String> = (0..256).map(|m| format!("p{m}/own")).collect();

        // When the index of the files is built in the walk room of the server
        let classes = whole_index(&rules, &paths, (OWNER_INDEX_BYTES, WALK_BYTES));

        // Then it fits, and each file takes the owner of its own directory
        let Some(classes) = classes else {
            panic!("the walk passed its limit");
        };
        let who = Writers(&["*"]);
        assert_eq!(classes.groups(&who), last_valid_owners(&text, &paths, &who));
    }

    #[test]
    fn the_rules_under_a_wide_root_are_indexed_once_for_every_walk_within_the_rule_budget() {
        // Given 4096 rules `/shared/areaN/` beside a rule `/shared/changes/`, parsed with a
        // budget for shared steps and with none
        let areas = (0..4096).fold(String::new(), |text, n| {
            text + &format!("/shared/area{n}/ @w{n}\n")
        });
        let text = format!("{areas}/shared/changes/ @c\n");
        let paths = vec!["shared/changes/1.txt".to_owned()];
        let shared = Rules::of(text.clone(), LIMITS);
        let unshared = Rules::of(text.clone(), (0, COPY_LINES, MATCHER_BYTES));

        // When a walk of all rules, in a room that cannot index the 4096 rules, reads the
        // owners of a change
        let room = 256 << 10;
        let classes = whole_index(&shared, &paths, (OWNER_INDEX_BYTES, room));
        let without = whole_index(&unshared, &paths, (OWNER_INDEX_BYTES, room));

        // Then only the rules with a shared index fit, and the change takes its rule's owner
        let Some(classes) = classes else {
            panic!("the walk passed its limit");
        };
        assert!(without.is_none());
        let who = Writers(&["*"]);
        assert_eq!(classes.groups(&who), last_valid_owners(&text, &paths, &who));
    }

    #[test]
    fn a_change_beside_many_rules_of_other_directories_reads_only_the_rules_that_can_cover_it() {
        // Given 4096 rules `/shared/areaN/`, the rules `/shared/changes/`, `changes` and
        // `*.txt`, and rules that reach below the changed file, cut the name of its directory
        // short or name that directory at the root, parsed without a budget for shared steps
        let areas = (0..4096).fold(String::new(), |text, n| {
            text + &format!("/shared/area{n}/ @w{n}\n")
        });
        let text = format!(
            "{areas}/shared/changes/ @c\nchanges @n\n*.txt @t\n/shared/changes/1.txt/x @x\n\
             /shared/change @y\n/changes/ @z\n"
        );
        let paths = vec!["shared/changes/1.txt".to_owned()];
        let rules = Rules::of(text.clone(), (0, COPY_LINES, MATCHER_BYTES));

        // When a walk of the rules that the change can reach, in a room that cannot index the
        // 4096 rules, reads the owners of the change
        let mut room = 3;
        let classes = Classes::of(&rules, &paths, (OWNER_INDEX_BYTES, 256 << 10), &mut room);

        // Then it fits without the matcher of all rules, takes the room of the 3 rules that
        // can cover the change, and the change takes the owner of its last covering rule
        let Some(Some(classes)) = classes else {
            panic!("the walk passed its limit");
        };
        assert!(rules.whole.get().is_none());
        assert_eq!(room, 0);
        let who = Writers(&["*"]);
        assert_eq!(classes.groups(&who), [vec!["@t".to_owned()]]);
        assert_eq!(classes.groups(&who), last_valid_owners(&text, &paths, &who));
    }

    #[test]
    fn sibling_directories_that_many_globs_of_few_rules_cover_share_the_rules_they_lead_to() {
        // Given 128 globs `a{i}*a{j}` that each lead to 63 rules of their own, and a rule
        // `/D/own` for each of 256 sibling directories that every glob covers, where one copy
        // of the rules of all globs for each directory needs more than the walk room
        let globs: Vec<String> = (0..128)
            .map(|g| format!("{}*{}", "a".repeat(g / 8 + 1), "a".repeat(g % 8 + 1)))
            .collect();
        let shared = globs
            .iter()
            .enumerate()
            .fold(String::new(), |text, (g, glob)| {
                (0..63).fold(text, |text, n| text + &format!("/{glob}/q{g}x{n} @w{n}\n"))
            });
        let names: Vec<String> = (0..256)
            .map(|m| format!("{}x{m}{}", "a".repeat(16), "a".repeat(8)))
            .collect();
        let own = names
            .iter()
            .enumerate()
            .fold(String::new(), |text, (m, name)| {
                text + &format!("/{name}/own @o{m}\n")
            });
        let text = format!("{shared}{own}");
        let rules = Rules::of(text.clone(), LIMITS);
        let paths: Vec<String> = names.iter().map(|name| format!("{name}/own")).collect();

        // When the index of the files is built in the walk room of the server
        let classes = whole_index(&rules, &paths, (OWNER_INDEX_BYTES, WALK_BYTES));

        // Then it fits, and each file takes the owner of its own directory
        let Some(classes) = classes else {
            panic!("the walk passed its limit");
        };
        let who = Writers(&["*"]);
        assert_eq!(classes.groups(&who), last_valid_owners(&text, &paths, &who));
    }

    #[test]
    fn sibling_directories_that_many_globs_cover_hold_the_steps_of_the_globs_once() {
        // Given 256 globs `a{i}*a{j}` that each lead to a rule of their own, and a rule
        // `/D/own` for each of 1024 sibling directories that every glob covers, at the root
        // or under one parent
        let names: Vec<String> = (0..1024)
            .map(|m| format!("{}x{m}{}", "a".repeat(33), "a".repeat(8)))
            .collect();
        for parent in ["", "p/"] {
            let shared = (0..256).fold(String::new(), |text, g| {
                let glob = format!("{}*{}", "a".repeat(g / 8 + 1), "a".repeat(g % 8 + 1));
                text + &format!("/{parent}{glob}/q{g} @w{g}\n")
            });
            let text = names.iter().enumerate().fold(shared, |text, (m, name)| {
                text + &format!("/{parent}{name}/own @o{m}\n")
            });
            let rules = Rules::of(text.clone(), LIMITS);
            let paths: Vec<String> = names
                .iter()
                .map(|name| format!("{parent}{name}/own"))
                .collect();

            // When the index of the files is built in a walk room of 4 MiB, which holds the
            // steps of every glob for some of the directories but not for each
            let classes = whole_index(&rules, &paths, (OWNER_INDEX_BYTES, 4 << 20));

            // Then it fits, and each file takes the owner of its own directory
            let Some(classes) = classes else {
                panic!("the walk passed its limit under {parent:?}");
            };
            let who = Writers(&["*"]);
            assert_eq!(classes.groups(&who), last_valid_owners(&text, &paths, &who));
        }
    }

    #[test]
    fn a_directory_that_many_wide_globs_cover_reads_their_rules_as_one() {
        // Given 4 globs that each cover the directory `aaaa`, each leading to 64 names below
        // it and to 64 names at any depth under it, and files there that the rules of one
        // glob, of several globs or of none cover
        let patterns: Vec<String> = ["a???", "?a??", "??a?", "???a"]
            .iter()
            .flat_map(|glob| {
                (0..64).flat_map(move |j| [format!("/{glob}/q{j}"), format!("/{glob}/**/r{j}")])
            })
            .collect();
        let mut paths: Vec<String> = (0..30).map(|j| format!("aaaa/q{j}")).collect();
        paths.extend((0..30).map(|j| format!("aaaa/d/r{}", 2 * j)));
        paths.extend(
            ["aaaa/q5/r7", "aaaa/r64", "abaa/q1", "aaab/d/r2", "bbbb/q1"].map(String::from),
        );
        let paths: Vec<&str> = paths.iter().map(String::as_str).collect();

        // When the index finds the rules of the files, which share the steps of the 4 globs
        // Then each file has the rules that `covers` gives
        assert_covering(&patterns, &paths);
    }

    #[test]
    fn a_walk_over_one_directory_stops_once_it_holds_its_room() {
        // Given 64 rules `?{k}{c}*` that each take the letter c at place k of a name, and 2000
        // files in one directory whose names each match their own set of 16 rules
        let text = (0..16)
            .rev()
            .flat_map(|k| ['a', 'b', 'c', 'd'].map(|c| (k, c)))
            .fold(String::new(), |text, (k, c)| {
                text + &format!("{}{c}* @o{k}{c}\n", "?".repeat(k))
            });
        let rules = Rules::of(text.clone(), LIMITS);
        let paths: Vec<String> = (0..2000_u32)
            .map(|n| {
                let name: String = (0..16)
                    .map(|k| char::from(b"abcd"[(n >> (2 * k) & 3) as usize]))
                    .collect();
                format!("x/{name}")
            })
            .collect();

        // When the walk of their tree runs in 8 to 64 KiB of room past what the tree and its
        // lists for each node take
        let ((nodes, children, _), tree) = trie(&paths, usize::MAX).expect("no bound");
        let matcher = &whole(&rules).matcher;
        for extra in [8 << 10, 16 << 10, 32 << 10, 64 << 10] {
            let room = tree + nodes.len() * WALK_NODE + extra;
            let fixed = (
                Groups::new(&matcher.groups),
                Built::after(matcher.wide.next()),
            );
            let mut at = Stepper::new(fixed, room);
            at.outside = tree;
            let hits = matcher.hits(&rules.text, &paths, (&nodes, &children), &mut at);

            // Then it stops before it holds more than its room
            assert!(hits.is_none(), "the walk fitted in {room} bytes");
            assert!(at.held() <= room, "held {} of {room} bytes", at.held());
        }
        let room = tree_bytes(&paths) + (32 << 10);

        // And a read that splits the files gives each file the owners of its last rule
        let who = Writers(&["*"]);
        let split: Box<[Box<str>]> = paths.iter().map(|path| path.as_str().into()).collect();
        assert_eq!(
            rules.groups(&split, &who, room),
            last_valid_owners(&text, &paths, &who)
        );
    }

    #[test]
    fn rules_past_the_matcher_limit_give_each_file_the_owners_of_its_last_valid_rule() {
        // Given rules where one rule of 100 parts `a**` takes far more matcher room than the
        // others, read with matcher limits from none to the limit of the server
        let heavy = format!("/x/{}b", "a**".repeat(100));
        let text = format!(
            "* @carol\n/src/ @acme/owners\ndocs/ @bob\ndocs/ @nobody\n*.md @dave\n{heavy} @erin\n\
             [ab]/ @carol\n/src/legacy/\nsrc/api/ @erin @bob\nlib/ @bob\n/x/a*/ @dave\n"
        );
        let mut paths: Vec<String> = [
            "README.md",
            "a/b.txt",
            "docs/guide.md",
            "docs/x.txt",
            "lib/y.rs",
            "src/a.rs",
            "src/api/x.rs",
            "src/legacy/old.rs",
        ]
        .map(String::from)
        .into();
        paths.extend([
            format!("x/{}b", "a".repeat(100)),
            format!("x/{}b", "a".repeat(99)),
            format!("x/{}{}b", "a/".repeat(20), "a".repeat(80)),
        ]);
        let split: Box<[Box<str>]> = paths.iter().map(|path| path.as_str().into()).collect();
        let writers = [
            &["carol", "acme/owners", "bob", "dave", "erin"][..],
            &["carol", "bob"],
            &["erin"],
            &[],
        ];
        let wants: Vec<Vec<Vec<String>>> = writers
            .iter()
            .map(|&writers| last_valid_owners(&text, &paths, &Writers(writers)))
            .collect();
        let mut views_beside_single_rules = false;
        for limit in std::iter::once(0).chain((10..=25).map(|shift| 1 << shift)) {
            let rules = Rules::of(text.clone(), (WALK_BYTES, COPY_LINES, limit));
            let index = OwnerIndex::Paths(split.clone(), PartIndex::default());
            for (&writers, want) in writers.iter().zip(&wants) {
                // When the owners of the files are read from the rules and from an index of the
                // paths, which keeps what its first read builds
                let read = rules.groups(&split, &Writers(writers), WALK_BYTES);
                let indexed = index.groups(Some(&rules), &Writers(writers), WALK_BYTES);

                // Then each file has the owners of its last valid covering line
                assert_eq!(&read, want, "limit {limit}: {writers:?}");
                assert_eq!(&indexed, want, "limit {limit}: {writers:?}");
            }
            let OwnerIndex::Paths(_, parts) = &index else {
                panic!("not an index of paths");
            };
            assert!(parts.0.get().is_some_and(Option::is_some), "limit {limit}");
            let all = narrow(rules.all.len());
            let Some(heavy) = (0..all).find(|&i| rules.pattern(i) == heavy) else {
                panic!("no rule of the pattern {heavy}");
            };
            views_beside_single_rules |= rules.whole().is_none()
                && View::of(&rules, &vec![0]).is_some()
                && View::of(&rules, &vec![heavy]).is_none();
        }

        // And some limit reads the light rules through a matcher and the heavy rule alone
        assert!(views_beside_single_rules);
    }

    #[test]
    fn a_view_of_many_copies_of_one_pattern_fits_the_room_its_lists_take_at_their_peak() {
        // Given 262144 lines of `* @a` that differ only in their comment, whose lists and set
        // of seen lines take less than 18 MiB at their peak, and whose set of seen lines alone
        // takes more than 8 MiB
        let text: String = (0..262_144)
            .flat_map(|n: u32| ["* @a #".to_owned(), n.to_string(), "\n".to_owned()])
            .collect();
        let whole = |limit| {
            let rules = Rules::of(text.clone(), (WALK_BYTES, COPY_LINES, limit));
            rules.whole().map(|view| view.copies.len())
        };

        // When the rules are read as one view within the 32 MiB of a matcher, and within 8 MiB
        let (fitted, tight) = (whole(MATCHER_BYTES), whole(8 << 20));

        // Then the first holds every line as a copy of the one pattern, and the second does
        // not fit
        assert_eq!((fitted, tight), (Some(262_144), None));
    }

    #[test]
    fn a_view_takes_room_for_the_spare_slots_of_its_list_of_found_rules() {
        // Given 16 rules, a list of them all that holds no spare slot, and one with 1024
        let text: String = (0..16)
            .flat_map(|n: u32| ["/d".to_owned(), n.to_string(), " @a\n".to_owned()])
            .collect();
        let exact: Vec<u32> = (0..16).collect();
        let mut spacious = Vec::with_capacity(16 + 1024);
        spacious.extend(0..16_u32);
        let least = |found: &Vec<u32>| {
            least_room(1 << 20, |limit| {
                let rules = Rules::of(text.clone(), (WALK_BYTES, COPY_LINES, limit));
                View::of(&rules, found).is_some()
            })
        };

        // When the least room of a view of each list is found
        let (exact, spacious) = (least(&exact), least(&spacious));

        // Then the second takes the room of its 1024 spare slots more
        assert_eq!(spacious - exact, 1024 * size_of::<u32>());
    }

    #[test]
    fn a_push_that_reaches_more_rules_than_its_room_leaves_the_whole_view_to_the_first_read() {
        // Given two rules that cover any path, and a push that has room for none of them
        let text = "* @a\n*.md @b\n";
        let rules = Rules::of(text.to_owned(), LIMITS);
        let paths = vec!["README.md".to_owned(), "src/a.rs".to_owned()];
        let limits = (OWNER_INDEX_BYTES, WALK_BYTES);
        let who = Writers(&["*"]);

        // When the push indexes the files before and after a read builds the whole view
        let before = Classes::of(&rules, &paths, limits, &mut 0);
        let unbuilt = rules.whole.get().is_none();
        let built = rules.whole().is_some();
        let after = Classes::of(&rules, &paths, limits, &mut 0);

        // Then the first push leaves the view to the read, and a later push indexes the files
        // from the view that the read built
        assert!(before.is_none() && unbuilt && built);
        assert_eq!(
            after.flatten().map(|classes| classes.groups(&who)),
            Some(last_valid_owners(text, &paths, &who))
        );
    }

    #[test]
    fn a_read_leaves_unbuilt_the_index_that_its_push_found_past_its_limit() {
        // Given rules that a push reaches within its room, and a limit of the push that no
        // index of the files fits, below the limit of a read on purpose, as a read with the
        // same limit would find the index past it too
        let text = "* @a\n/src/ @b\n*.md @c\n";
        let rules = Rules::of(text.to_owned(), LIMITS);
        let paths = vec!["README.md".to_owned(), "src/a.rs".to_owned()];
        let who = Writers(&["*"]);

        // When the push indexes the files and a read takes their owners
        let index = OwnerIndex::of(&rules, paths.clone(), (0, WALK_BYTES), &mut 3);
        let read = index.groups(Some(&rules), &who, WALK_BYTES);

        // Then each file has the owners of its last valid covering line, and the read builds
        // no index of the files in the larger room it has
        assert_eq!(read, last_valid_owners(text, &paths, &who));
        let OwnerIndex::Paths(_, parts) = &index else {
            panic!("not an index of paths");
        };
        assert!(parts.0.get().is_some_and(Option::is_none));
    }

    #[test]
    fn a_push_whose_direct_build_passes_its_limit_indexes_the_files_with_the_matcher() {
        // Given a file that 64 lines cover, few enough for a direct build: `* @a`, then 63
        // copies of `* @b`, which the matcher keeps once, and the smallest limit that the
        // matcher fits
        let text = (0..63).fold("* @a\n".to_owned(), |text, _| text + "* @b\n");
        let rules = Rules::of(text.clone(), LIMITS);
        let paths = vec!["a.rs".to_owned()];
        let mut room = usize::MAX;
        let Some(found) = rules.reachable(&paths, &mut room) else {
            panic!("no reachable rules without a room");
        };
        assert_eq!(found.len() * paths.len(), DIRECT);
        let matcher = view(&rules, &found);
        let smallest = |fits: &dyn Fn(usize) -> bool| (0..4 << 10).find(|&limit| fits(limit));
        let by = |limit| Classes::by(&rules, &matcher, &paths, (limit, WALK_BYTES)).is_some();
        let direct = |limit| Classes::direct(&rules, &found, &paths, limit).is_some();
        let (Some(limit), Some(direct)) = (smallest(&by), smallest(&direct)) else {
            panic!("no build fits 4 KiB");
        };
        assert!(limit < direct);

        // When a push indexes the file in that limit
        let classes = Classes::of(&rules, &paths, (limit, WALK_BYTES), &mut room);

        // Then the push builds the index with the matcher, which gives the file the owners of
        // its last valid line
        let who = Writers(&["*"]);
        assert_eq!(
            classes.flatten().map(|classes| classes.groups(&who)),
            Some(last_valid_owners(&text, &paths, &who))
        );
    }

    #[test]
    fn a_closed_pull_keeps_the_index_of_its_files_without_their_paths() {
        // Given the paths of two files that a push with no room left to the first read
        let text = "* @a\n*.md @b\n";
        let rules = Rules::of(text.to_owned(), LIMITS);
        let paths = vec!["README.md".to_owned(), "src/a.rs".to_owned()];
        let limits = (OWNER_INDEX_BYTES, WALK_BYTES);
        let index = Arc::new(OwnerIndex::of(&rules, paths.clone(), limits, &mut 0));
        assert!(matches!(*index, OwnerIndex::Paths(..)));

        // When the pull closes
        let closed = OwnerIndex::closed(&index, Some(&rules));

        // Then it keeps only an index of the files, which gives each file the owners of its
        // last valid line without the rules
        let Some(closed) = closed else {
            panic!("the index of the files passed its limit");
        };
        let who = Writers(&["*"]);
        assert!(matches!(*closed, OwnerIndex::Classes(_)));
        assert_eq!(
            closed.groups(None, &who, WALK_BYTES),
            last_valid_owners(text, &paths, &who)
        );
    }

    #[test]
    fn a_copy_of_a_line_takes_no_room_for_the_set_of_seen_lines() {
        // Given 57344 lines of `* @a` that differ only in their comment, as many as a set of
        // 65536 slots holds, and the same lines after an older copy of the newest one
        let lines = |from| {
            (from..57_344)
                .flat_map(|n: u32| ["* @a #".to_owned(), n.to_string(), "\n".to_owned()])
                .collect::<String>()
        };
        let (plain, copied) = (lines(0), lines(57_343) + &lines(0));
        let fits = |text: &String, limit| {
            Rules::of(text.clone(), (WALK_BYTES, COPY_LINES, limit))
                .whole()
                .is_some()
        };

        // When the copied lines are read as one view in the least room of the plain lines and
        // the room of four more ids
        let room = least_room(1 << 24, |limit| fits(&plain, limit)) + 4 * size_of::<u32>();

        // Then the view fits, as the older copy, read when the set is full, grows no set
        assert!(fits(&copied, room));
    }

    #[test]
    fn a_rule_of_more_segments_than_a_tree_holds_covers_no_path_beside_the_other_rules() {
        // Given a rule of 200001 segments of literals and wildcards, a rule of 52 segments,
        // a rule of 51 segments, a rule of `**/` parts that take no segment and `*`, and
        // paths of up to 51 segments, the most that a tree of git holds
        let long: Vec<&str> = ["a", "*", "?"].into_iter().cycle().take(200_001).collect();
        let patterns = vec![
            format!("/{}", long.join("/")),
            format!("/{}", ["a"; 52].join("/")),
            format!("/{}", ["a"; 51].join("/")),
            format!("/a/{}b", "**/".repeat(60)),
            "*".to_owned(),
        ];
        let deepest = ["a"; 51].join("/");
        let paths = [deepest.as_str(), "a/b", "a/x/y/b", "a/b/c"];

        // When the index finds the rules of the paths
        // Then each path has the rules that `covers` gives
        assert_covering(&patterns, &paths);
    }

    #[test]
    fn the_keys_of_a_long_name_are_keys_of_the_rules_once_each() {
        // Given 16 rules `*a…a*` of 1 to 16 letters and a file whose name is 65536 letters
        let patterns: Vec<String> = (1..=16).map(|n| format!("*{}*", "a".repeat(n))).collect();
        let text = patterns
            .iter()
            .fold(String::new(), |text, pattern| text + pattern + " @o\n");
        let name = "a".repeat(1 << 16);

        // When the matcher makes the keys of the name
        let rules = Rules::of(text, LIMITS);
        let matcher = &whole(&rules).matcher;
        let mut keys = Vec::new();
        let made = matcher.keys(&name, narrow(name.len()), &mut keys, &mut (1 << 30));

        // Then it holds only keys that the rules name, each once, in room for a few of them
        assert!(made.is_some());
        assert!(keys.iter().all(|key| matcher.known.contains(key)));
        assert!(keys.windows(2).all(|pair| pair[0] < pair[1]));
        let room = 4 * matcher.known.len() + 8;
        assert!(keys.capacity() <= room, "room for {} keys", keys.capacity());

        // And each rule covers the file
        assert_covering(&patterns, &[&name]);
    }

    #[test]
    fn the_keys_of_a_name_that_repeats_one_word_take_room_only_for_its_own_keys() {
        // Given 4096 rules that each take a word of 8 digits inside a name, the first of them
        // 00000000, and a name that repeats 00000000 1000 times
        let words: Vec<String> = (0..4096_u32).map(|n| format!("{:08}", n * 7919)).collect();
        let text = words
            .iter()
            .fold(String::new(), |text, word| text + &format!("*{word}* @o\n"));
        let rules = Rules::of(text, LIMITS);
        let matcher = &whole(&rules).matcher;
        let name = "00000000".repeat(1000);

        // When the matcher makes the keys of the name in 1 KiB, room for 128 keys
        let mut keys = Vec::new();
        let made = matcher.keys(&name, narrow(name.len()), &mut keys, &mut (1 << 10));

        // Then the keys fit, each once, as the name holds only the keys of one rule of the
        // 4096
        assert!(made.is_some());
        assert!(!keys.is_empty() && keys.len() <= 2);
        assert!(keys.iter().all(|key| matcher.known.contains(key)));
        assert!(keys.windows(2).all(|pair| pair[0] < pair[1]));
    }

    #[test]
    fn the_keys_of_a_name_that_repeats_a_word_take_room_only_for_its_distinct_keys() {
        // Given four rules of a five-letter word each, and names that hold the four words and
        // one of them a second time, before the last word or after it
        let text = ["apple", "berry", "cocoa", "dates"]
            .iter()
            .fold(String::new(), |text, word| text + &format!("*{word}* @o\n"));
        let rules = Rules::of(text, LIMITS);
        let matcher = &whole(&rules).matcher;

        for name in [
            "apple-berry-cocoa-apple-dates",
            "apple-berry-cocoa-dates-dates",
        ] {
            for room in [32, 96] {
                // When the matcher makes the keys of the name in 32 bytes, room for 4 keys, or
                // in 96 bytes
                let mut keys = Vec::new();
                let made = matcher.keys(name, narrow(name.len()), &mut keys, &mut { room });

                // Then the four keys of the four words fit in a list of 4 keys in both rooms
                assert!(made.is_some(), "{name} {room}");
                assert_eq!((keys.len(), keys.capacity()), (4, 4), "{name} {room}");
            }
        }
    }

    #[test]
    fn a_walk_over_a_long_name_holds_the_keys_of_the_name_within_its_room() {
        // Given 4096 rules that each take a word of 8 digits inside a name, and a file whose
        // name holds every word
        let words: Vec<String> = (0..4096_u32).map(|n| format!("{:08}", n * 7919)).collect();
        let text = words
            .iter()
            .fold(String::new(), |text, word| text + &format!("*{word}* @o\n"));
        let rules = Rules::of(text, LIMITS);
        let paths = [words.concat()];
        let matcher = &whole(&rules).matcher;

        // When the walk runs in 16 KiB past its tree of paths, less than the keys of the name
        // may take, and in 2 MiB past it
        let tree = tree_bytes(&paths);
        let small = matcher.walk(&rules.text, &paths, tree + (16 << 10));
        let large = matcher.walk(&rules.text, &paths, tree + (2 << 20));

        // Then the first stops before it holds more than its room, and the second ends
        let Err(held) = small else {
            panic!("the walk fitted in 16 KiB past its tree");
        };
        assert!(held <= tree + (16 << 10), "held {held} bytes");
        assert!(large.is_ok());
    }

    #[test]
    fn the_keys_of_a_name_take_their_bytes_from_the_room_of_the_steps_after_them() {
        // Given 4096 rules that each take a word of 8 digits inside a name, and a name that
        // holds every word
        let words: Vec<String> = (0..4096_u32).map(|n| format!("{:08}", n * 7919)).collect();
        let text = words
            .iter()
            .fold(String::new(), |text, word| text + &format!("*{word}* @o\n"));
        let rules = Rules::of(text, LIMITS);
        let name = words.concat();
        let matcher = &whole(&rules).matcher;

        // When a walk with 2 MiB of room makes the keys of the name
        let fixed = (
            Groups::new(&matcher.groups),
            Built::after(matcher.wide.next()),
        );
        let mut at = Stepper::new(fixed, 2 << 20);
        let mut keys = Vec::new();
        let made = matcher.segment(&mut at, &name, &mut keys).is_some();

        // Then the room left for the steps of the name is 2 MiB less the bytes of its keys
        assert!(made);
        assert_ne!(list_bytes(&keys), 0);
        assert_eq!(at.room(), Some((2 << 20) - list_bytes(&keys)));
    }

    #[test]
    fn a_step_of_finished_rules_takes_room_only_for_the_union_it_makes() {
        // Given a matcher whose rule ends in one finished state, and 4096 entries of that state
        let rules = Rules::of("a @o\n".to_owned(), LIMITS);
        let matcher = &whole(&rules).matcher;
        let done = matcher
            .states
            .iter()
            .position(|at| matches!(at.step, Step::Done))
            .map_or(0, narrow);
        let mut found: Vec<(u32, u32)> = (0..4096).map(|group| (done, group)).collect();

        // When the step runs in 64 KiB, more than the 48 KiB of the list of the 4096 groups it
        // joins and of the union that keeps them twice
        let mut groups = Groups::new(&matcher.groups);
        let mut built = Built::after(matcher.wide.next());
        let room = 64 << 10;
        let stepped = matcher.stepped(
            (&mut found, room),
            (&mut groups, &mut built),
            &mut Default::default(),
        );

        // Then it ends with the joined group of all 4096 entries for files and directories,
        // which the rule both takes, and no later step
        let stepped = stepped.expect("the step fits in its room");
        let joined = stepped.file.and_then(|id| groups.get(id));
        assert!(matches!(joined, Some(Group::Union(parts)) if parts.iter().copied().eq(0..4096)));
        assert_eq!(stepped.dir, stepped.file);
        assert!(stepped.frame.is_none() && stepped.scope.is_none());
    }

    #[test]
    fn an_index_build_takes_from_its_room_only_the_bytes_it_keeps_and_gives_back_its_entries() {
        // Given a matcher of the rule `*.rs`, and 64 entries of one of its states in a list
        // whose bytes the room no longer holds
        let rules = Rules::of("*.rs @o\n".to_owned(), LIMITS);
        let matcher = &whole(&rules).matcher;
        let glob = matcher
            .states
            .iter()
            .position(|at| matches!(at.step, Step::Glob))
            .map_or(0, narrow);
        let entries = || -> Steps { (0..64).map(|group| (glob, group)).collect() };
        let given = list_bytes(&entries());

        // When the built indexes add an index of those entries in 1 MiB, and then add the
        // same entries again
        let mut groups = Groups::new(&matcher.groups);
        let mut built = Built::after(matcher.wide.next());
        let before = built.held() + groups.held();
        let mut room = 1 << 20;
        let added = built.add(entries(), (&matcher.states, &mut room), &mut groups);
        let kept = built.held() + groups.held() - before;
        let built_room = room;
        let again = built.add(entries(), (&matcher.states, &mut room), &mut groups);

        // Then the first build leaves 1 MiB less what the indexes and groups hold after it,
        // with the bytes of the entries back, and the second finds the same index, keeps
        // nothing more and gives back the bytes of its entries
        assert!(added.is_some());
        assert_eq!(built_room, (1 << 20) - kept + given);
        assert_eq!(again, added);
        assert_eq!(built.held() + groups.held() - before, kept);
        assert_eq!(room, built_room + given);
    }

    #[test]
    fn an_index_build_fails_in_a_room_that_holds_what_it_keeps_but_not_its_work_lists() {
        // Given a matcher of the rule `*.rs`, 64 entries of one of its states, and the bytes
        // that the build of their index keeps beside the entries it gives back
        let rules = Rules::of("*.rs @o\n".to_owned(), LIMITS);
        let matcher = &whole(&rules).matcher;
        let glob = matcher
            .states
            .iter()
            .position(|at| matches!(at.step, Step::Glob))
            .map_or(0, narrow);
        let entries = || -> Steps { (0..64).map(|group| (glob, group)).collect() };
        let fresh = || {
            (
                Groups::new(&matcher.groups),
                Built::after(matcher.wide.next()),
            )
        };
        let (mut groups, mut built) = fresh();
        let mut room = 1 << 20;
        let fits = built.add(entries(), (&matcher.states, &mut room), &mut groups);
        let kept = (1 << 20) - room + list_bytes(&entries());

        // When a fresh build of the same entries gets only the room for what it keeps
        let (mut groups, mut built) = fresh();
        let mut room = kept;
        let tight = built.add(entries(), (&matcher.states, &mut room), &mut groups);

        // Then it fails rather than holds its work lists past its room
        assert!(fits.is_some());
        assert!(tight.is_none());
    }

    #[test]
    fn a_join_of_file_hits_takes_room_only_for_the_list_of_the_files() {
        // Given four steps that each end a file at one group and end no directory
        let rules = Rules::of("a @o\n".to_owned(), LIMITS);
        let matcher = &whole(&rules).matcher;
        let file = Stepped {
            file: Some(7),
            ..Stepped::default()
        };
        let mut out = vec![file; 4];

        // When they join in a walk with 16 bytes of room, room for the four groups of the files
        let fixed = (
            Groups::new(&matcher.groups),
            Built::after(matcher.wide.next()),
        );
        let mut at = Stepper::new(fixed, 0);
        at.budget = at.held() + 16;
        let made = super::joined(&mut at, &mut out);

        // Then the join fits and ends the files at that group, with no directory
        assert!(made.is_some());
        assert!(matches!(
            out.as_slice(),
            [Stepped {
                file: Some(7),
                dir: None,
                ..
            }]
        ));
    }

    #[test]
    fn a_join_of_hits_that_end_files_and_directories_at_one_group_takes_room_for_one_list() {
        // Given four steps that each end both a file and a directory at one group
        let rules = Rules::of("a @o\n".to_owned(), LIMITS);
        let matcher = &whole(&rules).matcher;
        let both = Stepped {
            file: Some(7),
            dir: Some(7),
            ..Stepped::default()
        };
        let mut out = vec![both; 4];

        // When they join in a walk with 16 bytes of room, room for one list of four groups
        let fixed = (
            Groups::new(&matcher.groups),
            Built::after(matcher.wide.next()),
        );
        let mut at = Stepper::new(fixed, 0);
        at.budget = at.held() + 16;
        let made = super::joined(&mut at, &mut out);

        // Then the join fits and ends both files and directories at that group
        assert!(made.is_some());
        assert!(matches!(
            out.as_slice(),
            [Stepped {
                file: Some(7),
                dir: Some(7),
                ..
            }]
        ));
    }

    #[test]
    fn a_wide_fan_that_does_not_fit_its_room_leaves_no_group_or_index_or_their_bytes_behind() {
        // Given 16 rules `/p*/qN` and 16 rules `/p*/**/zN`, so that the step of the wide glob
        // `p*` builds an index of the 16 globs and then one of the 16 double stars
        let text = (0..16).fold(String::new(), |text, n| {
            text + &format!("/p*/q{n} @w{n}\n/p*/**/z{n} @v{n}\n")
        });
        let rules = Rules::of(text, LIMITS);
        let matcher = &whole(&rules).matcher;

        // When the wide steps are made again in each room up to 8 KiB
        let rooms: Vec<_> = (0..8 << 10)
            .step_by(4)
            .map(|budget| {
                let mut groups = Groups::new(&matcher.groups);
                let (wide, fans) = matcher.wide_steps(&mut groups, budget);
                let ends = (groups.len(), wide.next(), groups.held() + wide.held());
                (budget, ends, fans.len())
            })
            .collect();

        // Then each room keeps the fan, or ends with no group and no index past those of the
        // matcher and no bytes held for them, and the largest room keeps it
        for &(budget, ends, fans) in &rooms {
            assert!(
                fans > 0 || ends == (matcher.groups.len(), 2, 0),
                "room {budget}"
            );
        }
        assert!(rooms.last().is_some_and(|&(.., fans)| fans > 0));
    }

    #[test]
    fn a_short_signature_whose_fans_are_cached_takes_no_room_for_a_fan_cache_or_a_signature_key() {
        // Given a matcher that cached the step of its wide fan `p*`, and a walk whose signature
        // holds only that fan, too few fans for the walk to cache the signature
        let text = (0..16).fold(String::new(), |text, n| {
            text + &format!("/p*/q{n} @w{n}\n/p*/**/z{n} @v{n}\n")
        });
        let rules = Rules::of(text, LIMITS);
        let matcher = &whole(&rules).matcher;
        let (&(source, fan), _) = matcher.wide_fans.iter().next().expect("a cached fan");
        let fixed = (
            Groups::new(&matcher.groups),
            Built::after(matcher.wide.next()),
        );
        let mut at = Stepper::new(fixed, 1 << 20);
        at.sig.push(fan);

        // When the walk makes the steps of the signature
        let mut out = Vec::new();
        let made = matcher.sig_steps(&mut at, source, &mut out);

        // Then it gives the cached step and holds no fan cache and no signature key of its own
        assert!(made.is_some());
        assert_eq!(out.len(), 1);
        assert_eq!((at.fans.capacity(), at.key.capacity()), (0, 0));
    }

    #[test]
    fn a_step_that_the_walk_does_not_cache_takes_no_room_for_the_step_cache_or_its_key() {
        // Given a matcher whose rule ends in one finished state, and a walk that found one
        // entry of that state, a step with no later index that the walk does not cache
        let rules = Rules::of("a @o\n".to_owned(), LIMITS);
        let matcher = &whole(&rules).matcher;
        let done = matcher
            .states
            .iter()
            .position(|at| matches!(at.step, Step::Done))
            .map_or(0, narrow);

        // When the step is made in each room from none up to 1 KiB, until one fits
        let fit = (0..1 << 10).find_map(|room| {
            let fixed = (
                Groups::new(&matcher.groups),
                Built::after(matcher.wide.next()),
            );
            let mut at = Stepper::new(fixed, 0);
            at.found.push((done, 0));
            at.budget = at.held() + room;
            let stepped = matcher.found_step(&mut at, START)?;
            Some((stepped, at))
        });

        // Then the step ends files and directories, caches nothing, holds no key, and the
        // smallest room it fits leaves less than one entry of the step cache
        let (stepped, at) = fit.expect("the step fits in 1 KiB");
        assert!(stepped.file.is_some() && stepped.dir.is_some());
        assert!(at.known.is_empty());
        assert_eq!(at.key.capacity(), 0);
        assert!(
            at.room()
                .is_some_and(|left| left < table_growth(&at.known, 1))
        );
    }

    #[test]
    fn a_short_step_that_leads_to_a_later_index_is_cached() {
        for (rule, step) in [("*.rs @o\n", Step::Glob), ("/a/**/b @o\n", Step::Segments)] {
            // Given a rule whose matcher has a state of that step, and a walk that found one
            // entry of that state
            let rules = Rules::of(rule.to_owned(), LIMITS);
            let matcher = &whole(&rules).matcher;
            let state = matcher
                .states
                .iter()
                .position(|at| at.step == step)
                .map_or(0, narrow);
            let fixed = (
                Groups::new(&matcher.groups),
                Built::after(matcher.wide.next()),
            );
            let mut at = Stepper::new(fixed, 1 << 20);
            at.found.push((state, 0));

            // When the walk makes the step
            let stepped = matcher.found_step(&mut at, START);

            // Then the step leads to a later index, a frame for a glob and a scope for
            // directories, and the walk caches it
            let index = stepped.and_then(|stepped| match step {
                Step::Glob => stepped.frame,
                _ => stepped.scope,
            });
            assert!(index.is_some(), "{rule}");
            assert_eq!(at.known.len(), 1, "{rule}");
        }
    }

    #[test]
    fn a_signature_that_a_full_set_of_seen_signatures_holds_is_seen_with_no_room_left() {
        // Given a walk with no room left whose set of seen signatures is full and holds the
        // hash of its signature key
        let mut at = Stepper::new((Groups::new(&[]), Built::after(2)), 0);
        at.key.extend([START, 7, 9]);
        let hash = FixedState::default().hash_one(at.key.as_slice());
        at.seen_sigs = HashSet::with_capacity_and_hasher(3, FixedState::default());
        at.seen_sigs.extend([hash, hash ^ 1, hash ^ 2]);
        assert_eq!(at.seen_sigs.len(), at.seen_sigs.capacity());
        at.budget = at.held();

        // When the walk asks whether it saw the signature before
        let seen = super::seen_before(&mut at);

        // Then it did
        assert_eq!(seen, Some(true));
    }

    #[test]
    fn a_block_whose_use_count_a_full_table_holds_is_counted_with_no_room_left() {
        // Given a walk that built two indexes of the rule `*.rs`, with no room left and a full
        // table of use counts that holds a count of 0 for the block of both indexes
        let rules = Rules::of("*.rs @o\n".to_owned(), LIMITS);
        let matcher = &whole(&rules).matcher;
        let glob = matcher
            .states
            .iter()
            .position(|at| matches!(at.step, Step::Glob))
            .map_or(0, narrow);
        let fixed = (
            Groups::new(&matcher.groups),
            Built::after(matcher.wide.next()),
        );
        let mut at = Stepper::new(fixed, 0);
        let mut room = 1 << 20;
        let block: Vec<u32> = (0..2)
            .filter_map(|group| {
                let entries = vec![(glob, group)];
                at.built
                    .add(entries, (&matcher.states, &mut room), &mut at.groups)
            })
            .collect();
        let hash = FixedState::default().hash_one(block.as_slice());
        at.uses = HashMap::with_capacity_and_hasher(3, FixedState::default());
        at.uses.extend([(hash, 0), (hash ^ 1, 0), (hash ^ 2, 0)]);
        assert_eq!(at.uses.len(), at.uses.capacity());
        at.budget = at.held();

        // When the walk counts the block for no reader
        let merged = matcher.merged_block(&mut at, &block, 0);

        // Then the block, used by no reader, is left unmerged
        assert_eq!(block.len(), 2);
        assert_eq!(merged, Some(NONE));
    }

    #[test]
    fn a_segment_that_its_full_memo_marked_takes_no_room_for_a_new_memo_entry() {
        // Given the rule `/p*/q*/r`, a walk that stepped from the start into the directory `p1`,
        // and a memo of 3 slots that marked the segment `q1` from that directory, with one more
        // segment or two
        let rules = Rules::of("/p*/q*/r @o\n".to_owned(), LIMITS);
        let matcher = &whole(&rules).matcher;
        let smallest = |others: &[&'static str]| {
            (0..4 << 10).find_map(|room| {
                let fixed = (
                    Groups::new(&matcher.groups),
                    Built::after(matcher.wide.next()),
                );
                let mut at = Stepper::new(fixed, 1 << 20);
                let (mut first, mut next, mut out) = (Vec::new(), Vec::new(), Vec::new());
                let p1 = matcher.segment(&mut at, "p1", &mut first)?;
                matcher.step(&rules.text, &mut at, START, &p1, &mut out)?;
                let frame = out.first()?.frame?;
                at.memo = HashMap::with_capacity_and_hasher(3, FixedState::default());
                at.memo.insert((frame, "q1"), (NONE, NONE));
                at.memo
                    .extend(others.iter().map(|&text| ((frame, text), (NONE, NONE))));
                let slots = at.memo.capacity();
                let q1 = matcher.segment(&mut at, "q1", &mut next)?;
                at.budget = at.held() + room;
                matcher.step(&rules.text, &mut at, frame, &q1, &mut out)?;
                Some((room, at.memo.capacity() == slots))
            })
        };

        // When the walk steps into `q1` in each room up to 4 KiB, with a free slot in the memo
        // and with a full memo
        let (free, full) = (smallest(&["x1"]), smallest(&["x1", "x2"]));

        // Then the full memo needs no more room and keeps its slots, since the entry of `q1` is
        // already there
        assert!(free.is_some());
        assert_eq!(full.map(|(room, _)| room), free.map(|(room, _)| room));
        assert_eq!(full.map(|(_, kept)| kept), Some(true));
    }

    #[test]
    fn a_segment_step_needs_room_for_its_new_parts_and_its_memo_entry_one_at_a_time() {
        // Given the rule `/p*/q*/r`, a walk that stepped from the start into the directory `p1`
        // and holds 64 parts in a full list, and a memo of 3 slots with other segments in two
        // or three of them
        let rules = Rules::of("/p*/q*/r @o\n".to_owned(), LIMITS);
        let matcher = &whole(&rules).matcher;
        let smallest = |others: &[&'static str]| {
            (0..16 << 10).find_map(|room| {
                let fixed = (
                    Groups::new(&matcher.groups),
                    Built::after(matcher.wide.next()),
                );
                let mut at = Stepper::new(fixed, 1 << 20);
                let (mut first, mut next, mut out) = (Vec::new(), Vec::new(), Vec::new());
                let p1 = matcher.segment(&mut at, "p1", &mut first)?;
                matcher.step(&rules.text, &mut at, START, &p1, &mut out)?;
                let frame = out.first()?.frame?;
                at.parts = Vec::with_capacity(64);
                at.parts.extend(std::iter::repeat_n(Stepped::default(), 64));
                at.memo = HashMap::with_capacity_and_hasher(3, FixedState::default());
                at.memo
                    .extend(others.iter().map(|&text| ((frame, text), (NONE, NONE))));
                let q1 = matcher.segment(&mut at, "q1", &mut next)?;
                at.budget = at.held() + room;
                matcher.step(&rules.text, &mut at, frame, &q1, &mut out)?;
                Some(room)
            })
        };

        // When the walk steps into `q1` in each room up to 16 KiB, with a free slot in the
        // memo and with a full memo
        let (free, full) = (smallest(&["x1", "x2"]), smallest(&["x1", "x2", "x3"]));

        // Then the full memo needs no more room, since its growth comes after the parts gave
        // back their old list, which is larger
        assert!(free.is_some());
        assert_eq!(full, free);
    }

    #[test]
    fn a_signature_step_needs_room_for_its_new_parts_and_its_cache_entry_one_at_a_time() {
        // Given 9 rules `/aN*/x`, whose 9 fans make a signature that the walk saw before, a walk
        // that holds 64 parts in a full list, and a signature cache of 3 slots with other
        // signatures in two or three of them
        let text = (0..9).fold(String::new(), |text, n| text + &format!("/a{n}*/x @o\n"));
        let rules = Rules::of(text, LIMITS);
        let matcher = &whole(&rules).matcher;
        assert_eq!((matcher.start.fans.len(), matcher.wide_fans.len()), (9, 0));
        let sig: Vec<u32> = (0..9).collect();
        let key: Vec<u32> = std::iter::once(START).chain(sig.iter().copied()).collect();
        let smallest = |others: u32| {
            (0..16 << 10).find(|&room| {
                let fixed = (
                    Groups::new(&matcher.groups),
                    Built::after(matcher.wide.next()),
                );
                let mut at = Stepper::new(fixed, 0);
                at.sig.extend_from_slice(&sig);
                at.seen_sigs
                    .insert(FixedState::default().hash_one(key.as_slice()));
                at.parts = Vec::with_capacity(64);
                at.parts.extend(std::iter::repeat_n(Stepped::default(), 64));
                at.sigs = HashMap::with_capacity_and_hasher(3, FixedState::default());
                at.sigs
                    .extend((0..others).map(|n| (vec![NONE, n].into_boxed_slice(), (0, 0))));
                at.budget = at.held() + room;
                matcher.sig_steps(&mut at, START, &mut Vec::new()).is_some()
            })
        };

        // When the walk makes the steps of the signature in each room up to 16 KiB, with a free
        // slot in the cache and with a full cache
        let (free, full) = (smallest(2), smallest(3));

        // Then the full cache needs no more room, since its growth comes after the parts gave
        // back their old list, which is larger
        assert!(free.is_some());
        assert_eq!(full, free);
    }

    #[test]
    fn a_merged_block_needs_room_for_its_cache_entry_only_after_its_index() {
        // Given a walk that built two indexes of the rule `*.rs`, and a merge cache of 3 slots
        // with other blocks in two or three of them
        let rules = Rules::of("*.rs @o\n".to_owned(), LIMITS);
        let matcher = &whole(&rules).matcher;
        let glob = matcher
            .states
            .iter()
            .position(|at| matches!(at.step, Step::Glob))
            .map_or(0, narrow);
        let cache = |others: u32| -> HashMap<Box<[u32]>, u32, FixedState> {
            let mut cache = HashMap::with_capacity_and_hasher(3, FixedState::default());
            cache.extend((0..others).map(|n| (vec![NONE, n].into_boxed_slice(), n)));
            cache
        };
        let smallest = |others: u32| {
            (0..16 << 10).find(|&room| {
                let fixed = (
                    Groups::new(&matcher.groups),
                    Built::after(matcher.wide.next()),
                );
                let mut at = Stepper::new(fixed, 0);
                let mut spare = 1 << 20;
                let block: Vec<u32> = (0..2)
                    .filter_map(|group| {
                        let entries = vec![(glob, group)];
                        at.built
                            .add(entries, (&matcher.states, &mut spare), &mut at.groups)
                    })
                    .collect();
                at.merged = cache(others);
                at.budget = at.held() + room;
                matcher
                    .merged_block(&mut at, &block, 1)
                    .is_some_and(|id| id != NONE)
            })
        };

        // When the walk merges the block of both indexes for one reader in each room up to
        // 16 KiB, with a free slot in the cache and with a full cache
        let (free, full) = (smallest(2), smallest(3));

        // Then the full cache needs less than one growth of the cache more, since the index
        // build gives back its list of entries before the cache grows
        let growth = table_growth(&cache(3), 1);
        assert!(
            free.zip(full)
                .is_some_and(|(free, full)| full < free + growth)
        );
    }

    #[test]
    fn a_lent_list_shrinks_only_in_room_for_its_items_and_keeps_its_slots_otherwise() {
        // Given a walk with no room left that lent a list of 4 items in 8 slots
        let mut at = Stepper::new((Groups::new(&[]), Built::after(2)), 0);
        let mut list = Vec::<u32>::with_capacity(8);
        list.extend(0..4);
        at.lend(&list);
        at.budget = at.held();
        let held = at.held();

        // When the walk shrinks the list
        at.shrink_lent(&mut list);

        // Then the list keeps its 8 slots and the walk holds the same bytes
        assert_eq!((list.capacity(), at.held()), (8, held));

        // When the walk has room for the 4 items of the list and shrinks it
        at.budget = held + 16;
        at.shrink_lent(&mut list);

        // Then the list shrinks to its items, and the walk holds its 4 spare slots less
        assert_eq!((list.capacity(), at.held()), (4, held - 16));
    }

    #[test]
    fn a_fan_step_needs_room_for_its_cache_entry_only_after_its_step() {
        // Given 6 rules `/p*/qN`, whose fan `p*` leads to 6 steps that the matcher does not cache
        let text = (0..6).fold(String::new(), |text, n| text + &format!("/p*/q{n} @w{n}\n"));
        let rules = Rules::of(text, LIMITS);
        let matcher = &whole(&rules).matcher;
        assert!(matcher.wide_fans.is_empty());
        let smallest = |slots: usize| {
            (0..4 << 10).find(|&room| {
                let fixed = (
                    Groups::new(&matcher.groups),
                    Built::after(matcher.wide.next()),
                );
                let mut at = Stepper::new(fixed, 0);
                at.fans = HashMap::with_capacity_and_hasher(slots, FixedState::default());
                at.budget = at.held() + room;
                matcher.fan_step(&mut at, START, 0).is_some()
            })
        };

        // When the fan step is made in each room up to 4 KiB, by a walk whose fan cache has
        // free slots and by one whose fan cache must grow
        let (free, grown) = (smallest(3), smallest(0));

        // Then the walk whose cache must grow needs less than one growth of the cache more,
        // since the step gives back its temporary lists before the cache grows
        let growth = table_growth(&HashMap::<(u32, u32), Stepped, FixedState>::default(), 1);
        assert!(
            free.zip(grown)
                .is_some_and(|(free, grown)| grown < free + growth)
        );
    }

    #[test]
    fn a_wide_fan_needs_room_for_its_cache_entry_only_after_its_step() {
        // Given 16 rules `/p*/qN` and 16 rules `/p*/**/zN`, whose wide fan `p*` leads to 32 steps
        let text = (0..16).fold(String::new(), |text, n| {
            text + &format!("/p*/q{n} @w{n}\n/p*/**/z{n} @v{n}\n")
        });
        let rules = Rules::of(text, LIMITS);
        let matcher = &whole(&rules).matcher;
        let ((source, fan), _) = matcher.wide_fans.iter().next().expect("a cached fan");
        assert_eq!((*source, matcher.wide_fans.len()), (START, 1));
        let step = |budget: usize| {
            let mut groups = Groups::new(&matcher.groups);
            let base = groups.held();
            let mut wide = Built::after(2);
            let (mut found, mut scratch) = (Vec::new(), [Vec::new(), Vec::new(), Vec::new()]);
            let mut room = budget;
            matcher.start.expand(&[*fan], &mut found, &mut room)?;
            let fanned = (found.as_mut_slice(), room);
            matcher.stepped(fanned, (&mut groups, &mut wide), &mut scratch)?;
            let lists = list_bytes(&found) + scratch.iter().map(list_bytes).sum::<usize>();
            Some(wide.held() + groups.held() - base + lists)
        };

        // When the step of the fan alone, and the wide steps, are made in each room up to 16 KiB
        let alone = (0..16 << 10).find(|&budget| step(budget).is_some());
        let cached = (0..16 << 10).find(|&budget| {
            let mut groups = Groups::new(&matcher.groups);
            !matcher.wide_steps(&mut groups, budget).1.is_empty()
        });

        // Then the wide steps cache the fan in the larger of the room of its step alone and
        // the room of what the step keeps with one growth of the fan cache
        let growth = table_growth(&HashMap::<(u32, u32), Stepped, FixedState>::default(), 1);
        let kept = step(1 << 30).map(|kept| kept + growth);
        assert!(alone.is_some() && kept.is_some());
        assert_eq!(cached, alone.zip(kept).map(|(alone, kept)| alone.max(kept)));
    }

    #[test]
    fn a_direct_build_gives_back_the_list_of_its_scan_before_it_builds_its_chains() {
        // Given the rule `a`, 4 rules `zN` that cover no path, and the path `a`
        let text = (0..4).fold("a @o\n".to_owned(), |text, n| text + &format!("z{n} @o\n"));
        let rules = Rules::of(text, LIMITS);
        let paths = ["a".to_owned()];
        let smallest = |found: &[u32]| {
            (0..4 << 10).find(|&limit| Classes::direct(&rules, found, &paths, limit).is_some())
        };

        // When a direct build of the rule `a` alone, and of all 5 rules, is made in each limit
        // up to 4 KiB
        let (alone, all) = (smallest(&[0]), smallest(&[0, 1, 2, 3, 4]));

        // Then the rules that cover no path need no more room, since the list that scanned
        // them is gone before the chains are built
        assert!(alone.is_some());
        assert_eq!(all, alone);
    }

    #[test]
    fn a_key_list_that_cannot_grow_keeps_repeated_keys_out_and_takes_new_ones_while_it_has_slots() {
        // Given 16 rules of a word each, and a name whose words come once, then the 13th four
        // times, the 14th three times, the 15th twice and the 16th twice
        let words: Vec<String> = (0..16).map(|n| format!("k{n:02}qz")).collect();
        let text = words
            .iter()
            .fold(String::new(), |text, word| text + &format!("*{word}* @o\n"));
        let rules = Rules::of(text, LIMITS);
        let matcher = &whole(&rules).matcher;
        let repeats = [1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 4, 3, 2, 2];
        let name = words
            .iter()
            .zip(repeats)
            .flat_map(|(word, times)| std::iter::repeat_n(word.as_str(), times))
            .collect::<Vec<_>>()
            .join("-");

        // When the matcher makes the keys of the name in 192 bytes, room for a list of 16 keys
        // and its growth from 8, but not for a growth to 32
        let mut keys = Vec::new();
        let made = matcher.keys(&name, narrow(name.len()), &mut keys, &mut 192);

        // Then the 16 keys of the 16 words fit, each once and in order, in the list of 16
        assert!(made.is_some());
        assert_eq!((keys.len(), keys.capacity()), (16, 16));
        assert!(keys.windows(2).all(|pair| pair[0] < pair[1]));
    }

    #[test]
    fn the_tail_of_a_key_list_that_cannot_grow_takes_each_new_key_once_until_it_is_full() {
        // Given a list of 3 sorted keys with room for 15 more, and 15 new keys in falling
        // order, each followed by a repeat of every new key before it
        let mut keys = Vec::with_capacity(18);
        keys.extend([1000, 2000, 3000]);
        let new: Vec<u64> = (1..=15).rev().collect();

        // When each key is added to the tail after the 3 sorted keys
        let added = new.iter().enumerate().all(|(n, &key)| {
            super::add_to_runs(&mut keys, 3, key).is_some()
                && new
                    .get(..n)
                    .unwrap_or_default()
                    .iter()
                    .all(|&seen| super::add_to_runs(&mut keys, 3, seen).is_some())
        });

        // Then each new key is in the tail once, every key again finds its place in the full
        // list, and only a key not yet in it does not fit
        assert!(added);
        let mut tail = keys.get(3..).unwrap_or_default().to_vec();
        tail.sort_unstable();
        assert_eq!(tail, (1..=15).collect::<Vec<u64>>());
        assert!(
            new.iter()
                .all(|&key| super::add_to_runs(&mut keys, 3, key).is_some())
        );
        assert_eq!(keys.len(), 18);
        assert!(super::add_to_runs(&mut keys, 3, 16).is_none());
    }

    #[test]
    fn the_bound_of_a_rule_build_holds_the_lists_of_the_scan_of_the_rule() {
        // Given a build whose lists and tables have room for each state of the rules below
        let cores = ["a/b", "a*/b*", "a/b/c/d/e", "a/b/c/d/e/f", "a*/**/b*/c?/**"];
        let text = cores.join(" ");
        let room = 1 << 10;
        let build = Build {
            text: &text,
            states: Vec::with_capacity(room),
            tokens: Vec::with_capacity(room),
            exits: Vec::with_capacity(room),
            texts: HashMap::with_capacity_and_hasher(room, FixedState::default()),
            globs: HashMap::with_capacity_and_hasher(room, FixedState::default()),
            regions: HashMap::with_capacity_and_hasher(room, FixedState::default()),
            scopes: HashMap::with_capacity_and_hasher(room, FixedState::default()),
            done: HashMap::with_capacity_and_hasher(room, FixedState::default()),
        };

        for (at, core) in cores.iter().scan(0, |at, core| {
            let start = *at;
            *at += core.len() + 1;
            Some((start..start + core.len(), core))
        }) {
            // When the build takes the bound of the rule
            let most = build.most(core.len(), Some(parts(core.as_bytes())));

            // Then the bound holds the lists of slashes and runs that the scan of the rule makes
            let (slashes, runs) = scan(&text, at);
            assert!(most >= list_bytes(&slashes) + list_bytes(&runs), "{core}");
        }
    }

    #[test]
    fn the_table_model_gives_the_capacity_and_the_growth_of_a_table_that_gives_items_back() {
        type Table = HashMap<u64, (u32, u32), FixedState>;
        let entry = size_of::<(u64, (u32, u32))>();
        let capacity_of = |items: usize| match buckets(items) {
            0 => 0,
            buckets if buckets < 8 => buckets - 1,
            buckets => buckets / 8 * 7,
        };

        // Given tables made for each count of items up to 4096
        for items in 0..=4096 {
            let table = Table::with_capacity_and_hasher(items, FixedState::default());

            // Then each has the capacity of the bucket count of the model
            assert_eq!(table.capacity(), capacity_of(items), "{items}");
        }

        // Given a table that gives back its older half of more than 16 items each time it has
        // one free slot left, so that it rehashes some times in place
        let (mut table, mut full, mut oldest) = (Table::default(), 0, 0);
        let (mut grown, mut rehashed) = (0, 0);
        for key in 0..20_000_u64 {
            // When it takes one more item
            let (len, capacity) = (table.len(), table.capacity());
            let growth = kept_growth(&table, 1, full);
            let slots = capacity.max(full);
            table.insert(key, (0, 0));

            // Then it takes new slots of the size of the model, or keeps its slots
            if growth > 0 {
                assert_eq!(slot_bytes(table.capacity(), entry), growth, "{key}");
                grown += 1;
            } else {
                assert!(table.capacity() <= slots, "{key}");
                rehashed += usize::from(len == capacity);
            }
            if table.capacity() - table.len() == 1 && table.len() > 16 {
                full = full.max(table.capacity());
                let keep = table.len() / 2;
                while table.len() > keep {
                    table.remove(&oldest);
                    oldest += 1;
                }
            }
        }
        assert!(grown > 0 && rehashed > 0);
    }

    #[test]
    fn a_group_list_and_an_index_cache_that_drop_their_newer_half_keep_the_slots_of_their_tables() {
        // Given a group list and an index cache that each drop their newer half of more than 16
        // entries each time their table has one free slot left
        let (mut groups, mut built, mut room) = (Groups::new(&[]), Built::after(2), 1 << 30);
        let cost = 2 * size_of::<(u32, u32)>() + Index::default().bytes();
        for n in 0..20_000_u32 {
            assert!(groups.union(&mut vec![n, n + 1], &mut room).is_some());
            let key: Box<[(u32, u32)]> = [(n, n)].into();
            built.bytes += cost;
            built.entries.push(key.clone());
            built.indexes.push(Index::default());
            built.ids.insert(key, narrow(built.next() - 1));

            // When the entries past the older half are dropped
            if groups.unions.capacity() - groups.unions.len() == 1 && groups.unions.len() > 16 {
                let (held, len) = (groups.held(), groups.len());
                groups.truncate(len / 2);

                // Then the group list holds its bytes less the two copies of each dropped union
                assert_eq!(groups.held(), held - 16 * (len - len / 2), "{n}");
            }
            if built.ids.capacity() - built.ids.len() == 1 && built.ids.len() > 16 {
                let (held, len) = (built.held(), built.indexes.len());
                built.truncate(2 + len / 2);

                // Then the index cache holds its bytes less the index and key copies of each
                // dropped entry
                assert_eq!(built.held(), held - cost * (len - len / 2), "{n}");
            }
        }
    }

    #[test]
    fn a_step_through_a_long_name_keeps_each_exit_it_crosses_once_within_its_room() {
        // Given a rule that starts with `**a` and then repeats `**/a` 200 times, so that its
        // first `**` stays on every character and each later `**/` can leave the name after
        // each `a`, and the state of its matcher that reads the whole rule token by token
        let rules = Rules::of(format!("/**a{}y @o\n", "**/a".repeat(200)), LIMITS);
        let matcher = &whole(&rules).matcher;
        let widest = matcher
            .states
            .iter()
            .enumerate()
            .max_by_key(|(_, at)| at.tokens.len());
        let state = widest.map_or(0, |(s, _)| narrow(s));
        let name = "a".repeat(5_000);

        // When the state steps through a name of 5000 times `a` in a room of 256 KiB
        let (mut out, mut room) = (Vec::new(), 1 << 18);
        let stepped = matcher.step_on(&rules.text, (state, 0), &name, (&mut out, &mut room));

        // Then the step ends within its room with each of the 200 exits once, as it keeps
        // each exit it crosses once
        assert!(stepped.is_some());
        out.sort_unstable();
        out.dedup();
        assert_eq!(out.len(), 200);
    }

    #[test]
    fn a_walk_that_checks_a_long_name_of_other_than_ascii_with_a_glob_stops_within_its_room() {
        // Given a rule `*é*` that the walk checks with the glob, and a file whose name holds
        // 512 KiB of `a` around an `é`, which the glob reads as 2 MiB of chars
        let rules = Rules::of("*é* @o\n".to_owned(), LIMITS);
        let half = "a".repeat(1 << 18);
        let paths = [format!("{half}é{half}")];
        let matcher = &whole(&rules).matcher;

        // When the walk runs in 1 MiB past its tree of paths
        let walked = matcher.walk(&rules.text, &paths, tree_bytes(&paths) + (1 << 20));

        // Then it stops before the glob copies the name
        assert!(walked.is_err());
    }

    fn part_of_lists(lists: &[&[u32]]) -> Classes {
        let classes = lists
            .iter()
            .flat_map(|list| list.iter())
            .max()
            .map_or(0, |&c| c + 1);
        Classes {
            owners: vec![vec![Box::from("@o")].into_boxed_slice()].into(),
            chains: vec![(0, 0); classes as usize].into(),
            chain_ends: (1..=classes).collect(),
            lists: lists.iter().flat_map(|list| list.iter().copied()).collect(),
            list_ends: lists
                .iter()
                .scan(0, |end, list| {
                    *end += narrow(list.len());
                    Some(*end)
                })
                .collect(),
        }
    }

    #[test]
    fn a_merge_keeps_once_a_class_list_that_many_files_share() {
        // Given a part of the rules whose 110000 files share one list of 1000 classes, which
        // takes 440 MB once each file holds a copy of the list
        let shared: Vec<u32> = (0..1000).collect();
        let part = part_of_lists(&[&shared]);
        let mut merged = Merged::new(110_000);

        // When the merge adds the part and builds the classes within the owner index limit
        let added = merged.add(part, &vec![0; 110_000], OWNER_INDEX_BYTES);
        let classes = merged.into_classes(OWNER_INDEX_BYTES);

        // Then the classes hold the shared list once
        assert!(added.is_some());
        let classes = classes.unwrap_or_else(|| panic!("the classes fit"));
        assert_eq!(
            (&*classes.lists, &*classes.list_ends),
            (&shared[..], &[1000][..])
        );
    }

    #[test]
    fn a_merge_holds_the_owner_lists_of_a_part_once_as_it_takes_them() {
        // Given a part whose one owner list holds 25000 names of 12 bytes, 700 KB with their
        // pointers, and a merge of 1000 files
        let names: Box<[Box<str>]> = (0..25_000)
            .map(|n| format!("@owner-{n:05}").into())
            .collect();
        let part = Classes {
            owners: vec![names].into(),
            ..part_of_lists(&[&[0]])
        };
        let mut merged = Merged::new(1000);

        // When the merge adds the part within 1 MiB
        let added = merged.add(part, &[0; 1000], 1 << 20);

        // Then the part fits, as the merge takes the names without a copy, and the merge counts
        // the 25000 names and their 16-byte pointers once, as its table holds the list pointer
        assert!(added.is_some());
        assert!(merged.bytes() <= 1 << 20);
        assert_eq!(merged.names, 25_000 * (12 + 16));
    }

    #[test]
    fn a_merge_whose_class_lists_pass_its_limit_stops_before_it_builds_them() {
        // Given a part whose 1000 files share a list of 1000 classes and a part that gives each
        // file a class of its own, so that the 1000 lists of the files hold about 4 MB
        let shared: Vec<u32> = (0..1000).collect();
        let own: Vec<[u32; 1]> = (0..1000).map(|class| [class]).collect();
        let lists: Vec<&[u32]> = own.iter().map(<[u32; 1]>::as_slice).collect();
        let files: Vec<u32> = (0..1000).collect();
        let mut merged = Merged::new(1000);

        // When the merge adds both parts and builds the classes within 1 MiB
        let first = merged.add(part_of_lists(&[&shared]), &[0; 1000], 1 << 20);
        let second = merged.add(part_of_lists(&lists), &files, 1 << 20);
        let held = merged.bytes();
        let classes = merged.into_classes(1 << 20);

        // Then both parts fit while they are shared, and the lists of the files do not
        assert!(first.is_some() && second.is_some() && held <= 1 << 20);
        assert!(classes.is_none());
    }

    #[test]
    fn groups_expand_to_their_final_classes_only_within_their_room() {
        // Given a class of 1000 heads that then splits into one class for each head, and 100
        // groups that each held it before the splits
        let all: Vec<u32> = (0..1000).collect();
        let refined = || {
            let mut spare = 1 << 30;
            let mut parts = Partition::new(1000, &mut spare).expect("the heads fit");
            let mut out = Vec::new();
            parts
                .refine(&all, &mut out, &mut spare)
                .expect("the class fits");
            for head in 0..1000 {
                parts
                    .refine(&[head], &mut out, &mut spare)
                    .expect("the split fits");
            }
            parts
        };
        let (records, record_ends, times) =
            (vec![0; 100], (1..=100).collect::<Vec<u32>>(), [1; 100]);

        // When the groups expand to their final classes within one byte less than 100 times
        // 1000 class numbers take, and without a bound
        let tight = refined().finish((&records, &record_ends), &times, &mut (400_000 - 1));
        let (finals, final_ends) = refined()
            .finish((&records, &record_ends), &times, &mut (1 << 30))
            .expect("no bound");

        // Then the tight expansion refuses, and each group holds the 1000 classes
        assert!(tight.is_none());
        for group in 0..100 {
            let mut classes = run(&finals, &final_ends, group).to_vec();
            classes.sort_unstable();
            assert_eq!(classes, all);
        }
    }

    #[test]
    fn groups_expand_to_their_final_classes_in_the_room_that_the_refinement_gives_back() {
        // Given a class of 1024 heads whose first half then splits off into a second class, a
        // group that held the first class before the split and a group that holds the second
        let all: Vec<u32> = (0..1024).collect();
        let refined = || {
            let mut spare = 1 << 30;
            let mut parts = Partition::new(1024, &mut spare).expect("the heads fit");
            let (mut out, mut records) = (Vec::new(), Vec::new());
            for heads in [&all[..], &all[..512]] {
                parts
                    .refine(heads, &mut out, &mut spare)
                    .expect("the classes fit");
                records.extend_from_slice(&out);
            }
            (parts, records)
        };
        let (record_ends, times) = ([1, 2], [1, 2]);
        let (mut parts, records) = refined();
        let (mut counted, _) = refined();
        let held: usize = [
            &counted.place,
            &counted.class,
            &counted.marks,
            &counted.touched,
            &counted.parent,
        ]
        .map(list_bytes)
        .iter()
        .sum();

        // When the groups expand to their final classes with no room left, and in a room of
        // 1 MiB
        let finished = parts.finish((&records, &record_ends), &times, &mut 0);
        let mut spare = 1 << 20;
        let (finals, final_ends) = counted
            .finish((&records, &record_ends), &times, &mut spare)
            .expect("no bound");

        // Then they fit in the room that the lists of the refinement give back, the first group
        // holds both classes and the second only the second, the second class keeps the first
        // half of the heads, and the room ends short of only the final classes and their ends
        // after the refinement lists and the parent of each class are given back
        assert_eq!(finished, Some((vec![0, 1, 1], vec![2, 3])));
        let mut kept = parts.class(1).to_vec();
        kept.sort_unstable();
        assert_eq!(kept, all[..512]);
        assert_eq!(
            spare + list_bytes(&finals) + list_bytes(&final_ends),
            (1 << 20) + held
        );
    }

    #[test]
    fn a_class_holds_room_only_for_the_chains_it_keeps() {
        // Given 200000 rules of one class that differ only in their comment, so that they share
        // one owner list
        let text = (0..200_000)
            .map(|k| format!("* @a #{k}"))
            .collect::<Vec<_>>()
            .join("\n");
        let rules = Rules::of(text, LIMITS);

        // When their chains are built within 2 MiB, which their 1.6 MB of rule numbers fit,
        // but not also a chain for each of them
        let built = chains_of(&rules, (1, |_| 0..200_000), (0, 2 << 20));

        // Then the class keeps one chain, of the last rule
        let (owners, chains, ends) = built.expect("the chains fit");
        assert_eq!(owners.len(), 1);
        assert_eq!((&*chains, &*ends), (&[(199_999, 0)][..], &[1][..]));
    }

    #[test]
    fn an_owner_list_is_held_once_and_only_within_its_room() {
        // Given a rule of 300000 owners of two bytes, whose names copy to 5.4 MB
        let line = format!("*{}", " @a".repeat(300_000));
        let names = || codeowners::valid_owners(&line).into_iter().flatten();
        let mut interned = Interned::default();

        // When its owners are interned within the owner index limit, then within no limit
        // twice, and then a list of one other owner
        let tight = interned.id(names(), OWNER_INDEX_BYTES);
        let held_after_tight = (interned.owners.len(), interned.bytes());
        let first = interned.id(names(), usize::MAX);
        let again = interned.id(names(), usize::MAX);
        let other = interned.id(["@b"].into_iter(), usize::MAX);

        // Then the limit refuses the list before it holds any of it, and the list is held
        // once, apart from the other one
        assert_eq!(tight, None);
        assert_eq!(held_after_tight, (0, 0));
        assert_eq!((first, again, other), (Some(0), Some(0), Some(1)));
        assert_eq!(
            interned.owners.first().map(|list| list.len()),
            Some(300_000)
        );
        assert!(interned.bytes() >= 300_000 * (size_of::<Box<str>>() + 2));
    }

    #[test]
    fn an_owner_list_takes_room_for_one_growth_of_the_index_at_a_time() {
        // Given an index of 4 owner lists, whose lists of 4 slots are full, and a fifth list of
        // one owner of 2 bytes
        let mut interned = Interned::default();
        for name in ["@a", "@b", "@c", "@d"] {
            interned.id([name].into_iter(), usize::MAX);
        }
        let held = interned.bytes();
        let room = held + 8 * size_of::<Box<[Box<str>]>>();

        // When the list is interned in one byte less than the index and its 8 new owner slots
        // hold, and then in that room
        let tight = interned.id(["@e"].into_iter(), room - 1);
        let held_after_tight = interned.bytes();
        let fitted = interned.id(["@e"].into_iter(), room);

        // Then the first refuses before it holds more, and the second fits, as the old owner
        // slots are given back before the other lists, the table and the copy grow
        assert_eq!((tight, held_after_tight), (None, held));
        assert_eq!(fitted, Some(4));
    }

    #[test]
    fn classes_take_room_for_their_owner_slots_after_the_merge_gives_back_its_joins() {
        // Given a merge of one file in a part of 1024 owner lists and 1024 classes of one chain
        // each, whose chain lists of 1024 slots are full, and one list of 4 of the classes
        let merge = || {
            let part = Classes {
                owners: (0..1024)
                    .map(|n| vec![Box::from(format!("@o{n}"))].into_boxed_slice())
                    .collect(),
                chains: (0..1024).map(|class| (class, class)).collect(),
                chain_ends: (1..=1024).collect(),
                lists: Box::new([0, 1, 2, 3]),
                list_ends: Box::new([4]),
            };
            let mut merged = Merged::new(1);
            merged.add(part, &[0], usize::MAX).expect("no bound");
            merged
        };
        let merged = merge();
        let given = table_bytes(&merged.joined)
            + list_bytes(&merged.joins)
            + list_bytes(&merged.files)
            + list_bytes(&merged.lists)
            + list_bytes(&merged.list_ends);
        let room = merged.bytes() - given
            + (4 + 1) * size_of::<u32>()
            + 1024 * size_of::<Box<[Box<str>]>>();

        // When the classes are built in one byte less than the merge without its joins, its
        // file map and its source lists, and with the new list of 4 classes, its end and 1024
        // owner slots, and then in that room
        let tight = merge().into_classes(room - 1);
        let fitted = merge().into_classes(room);

        // Then the first refuses, and the second ends with the list, as the build gives back
        // its joins, its file map, its source lists, its flags and its stack of parts before it
        // takes the owner slots, and the full chain lists move without a copy
        assert!(tight.is_none());
        let classes = fitted.unwrap_or_else(|| panic!("the classes fit"));
        assert_eq!(&*classes.lists, &[0, 1, 2, 3]);
    }

    #[test]
    fn a_part_of_owner_lists_that_the_merge_holds_takes_no_room_for_new_owner_slots() {
        // Given a merge whose table of 3 owner lists is full, and a part of the same 3 lists
        // and no classes for one file
        let part = || Classes {
            owners: ["@a", "@b", "@c"]
                .map(|name| vec![Box::from(name)].into_boxed_slice())
                .into(),
            chains: Box::default(),
            chain_ends: Box::default(),
            lists: Box::default(),
            list_ends: Box::default(),
        };
        let mut merged = Merged::new(1);
        merged.add(part(), &[NONE], usize::MAX).expect("no bound");
        let room = merged.bytes() + part().bytes() + size_of::<u32>() + 3 * size_of::<u32>();

        // When the part is added in one byte less than the merge, the part with its file and
        // its 3 owner ids hold, and then in that room
        let tight = merged.add(part(), &[NONE], room - 1);
        let added = merged.add(part(), &[NONE], room);

        // Then the first refuses and the second fits, with the 3 owner lists held once
        assert_eq!((tight, added), (None, Some(())));
        assert_eq!(merged.owners.len(), 3);
    }

    #[test]
    fn a_part_that_grows_the_full_lists_of_a_merge_takes_room_for_one_list_at_a_time() {
        // Given a merge of a part of 1024 classes in 1024 lists of one class, whose chain, chain
        // end, list and list end slots are all full, and a part of one more class in one list
        let part = |classes: u32| Classes {
            owners: vec![vec![Box::from("@o")].into_boxed_slice()].into(),
            chains: vec![(0, 0); classes as usize].into(),
            chain_ends: (1..=classes).collect(),
            lists: (0..classes).collect(),
            list_ends: (1..=classes).collect(),
        };
        let merge = || {
            let mut merged = Merged::new(1);
            merged
                .add(part(1024), &[NONE], usize::MAX)
                .expect("no bound");
            merged
        };
        let merged = merge();
        let full = [&merged.chain_ends, &merged.lists, &merged.list_ends].map(Vec::capacity);
        assert_eq!((merged.chains.capacity(), full), (1024, [1024; 3]));
        let room = merged.bytes()
            + part(1).bytes()
            + size_of::<u32>()
            + list_bytes(&merged.chains)
            + list_bytes(&merged.chain_ends)
            + list_bytes(&merged.lists)
            + 2 * list_bytes(&merged.list_ends);

        // When the part is added in one byte less than the merge, the part with its file, the
        // doubled chain, chain end and list slots, and the old and new list end slots that grow
        // last hold, and then in that room
        let tight = merge().add(part(1), &[NONE], room - 1);
        let added = merge().add(part(1), &[NONE], room);

        // Then the first refuses and the second fits, as each list gives back its old slots
        // before the next one grows
        assert_eq!((tight, added), (None, Some(())));
    }

    #[test]
    fn a_part_that_grows_the_full_lists_and_owner_table_of_a_merge_takes_room_for_the_table_last() {
        // Given a merge of a part of 3 owner lists and 4 classes in 4 lists of one class, whose
        // owner table and chain, chain end, list and list end slots are all full, and a part of
        // one new owner list and one class in one list
        let part = |names: &[&str], classes: u32| Classes {
            owners: names
                .iter()
                .map(|&name| vec![Box::from(name)].into_boxed_slice())
                .collect(),
            chains: vec![(0, 0); classes as usize].into(),
            chain_ends: (1..=classes).collect(),
            lists: (0..classes).collect(),
            list_ends: (1..=classes).collect(),
        };
        let merge = || {
            let mut merged = Merged::new(1);
            merged
                .add(part(&["@a", "@b", "@c"], 4), &[NONE], usize::MAX)
                .expect("no bound");
            merged
        };
        let next = || part(&["@d"], 1);
        let merged = merge();
        let full = [&merged.chain_ends, &merged.lists, &merged.list_ends].map(Vec::capacity);
        assert_eq!((merged.chains.capacity(), full), (4, [4; 3]));
        assert_eq!((merged.owners.len(), merged.owners.capacity()), (3, 3));
        let mut grown = merge();
        grown.add(next(), &[NONE], usize::MAX).expect("no bound");
        let room = merged.bytes()
            + next().bytes()
            + size_of::<u32>()
            + list_bytes(&merged.chains)
            + list_bytes(&merged.chain_ends)
            + list_bytes(&merged.lists)
            + list_bytes(&merged.list_ends)
            + table_bytes(&grown.owners);

        // When the part is added in one byte less than the merge, the part with its file, the
        // doubled chain, chain end, list and list end slots and the new owner table that grows
        // last hold, and then in that room
        let tight = merge().add(next(), &[NONE], room - 1);
        let added = merge().add(next(), &[NONE], room);

        // Then the first refuses and the second fits, as the owner table grows after the four
        // lists give back their old slots
        assert_eq!((tight, added), (None, Some(())));
    }

    #[test]
    fn a_part_joins_its_files_after_it_gives_back_its_chains_and_lists() {
        // Given a new merge of one file and a part of one class in one list for that file
        let part = || Classes {
            owners: Box::default(),
            chains: Box::new([(0, NONE)]),
            chain_ends: Box::new([1]),
            lists: Box::new([0]),
            list_ends: Box::new([1]),
        };
        let mut joined = Merged::new(1);
        joined.add(part(), &[0], usize::MAX).expect("no bound");
        let room = joined.bytes() + size_of::<u32>();

        // When the part is added in one byte less than the merge with its lists, its join and
        // its join table, and the list of the file hold, and then in that room
        let tight = Merged::new(1).add(part(), &[0], room - 1);
        let added = Merged::new(1).add(part(), &[0], room);

        // Then the first refuses and the second fits, as the part gives back its chains and
        // lists once the merge holds them, before the file joins its list
        assert_eq!((tight, added), (None, Some(())));
        assert_eq!(joined.joins, [(NONE, 0, 1)]);
    }

    #[test]
    fn a_join_that_grows_the_join_table_and_list_takes_room_for_one_at_a_time() {
        // Given a merge of one join of the first of 5 files, whose join list has 4 slots and
        // whose join table has 3, and a part of 4 lists of one class for the other 4 files
        let part = |lists: u32| Classes {
            owners: Box::default(),
            chains: Box::new([(0, NONE)]),
            chain_ends: Box::new([1]),
            lists: vec![0; lists as usize].into(),
            list_ends: (1..=lists).collect(),
        };
        let files = [NONE, 0, 1, 2, 3];
        let merge = || {
            let mut merged = Merged::new(5);
            merged
                .add(part(1), &[0, NONE, NONE, NONE, NONE], usize::MAX)
                .expect("no bound");
            merged
        };
        let merged = merge();
        assert_eq!(merged.joins.capacity(), 4);
        assert_eq!(merged.joined.capacity(), 3);
        let mut grown = merge();
        grown.add(part(4), &files, usize::MAX).expect("no bound");
        let room = grown.bytes() + size_of_val(&files) + list_bytes(&merged.joins);

        // When the part is added in one byte less than the merge with its 5 joins, the files
        // and the old join list that the fourth new join grows after the join table, and then
        // in that room
        let tight = merge().add(part(4), &files, room - 1);
        let added = merge().add(part(4), &files, room);

        // Then the first refuses and the second fits, as the join table gives back its old
        // slots before the join list grows
        assert_eq!((tight, added), (None, Some(())));
        assert_eq!(grown.joins.len(), 5);
    }

    #[test]
    fn a_walk_takes_room_for_its_file_map_after_it_gives_back_its_lookup_tables() {
        // Given a walk of one directory with one hit of one class, which holds 1024 files
        let walk = Walk {
            groups: Groups::new(&[]),
            parent: vec![NONE, 0],
            hit_ends: vec![0, 1],
            hits: vec![0],
            files: vec![1; 1024],
        };
        let lists = |spare: usize| walk.lists(|_| &[0][..], &mut { spare });
        let (items, ends, _) = lists(1 << 20).expect("no bound");
        let room = (walk.parent.len() + walk.files.len()) * size_of::<u32>()
            + list_bytes(&items)
            + list_bytes(&ends);

        // When the class lists are built in one byte less than the map of nodes, the map of
        // files and the lists of classes, and then in that room
        let tight = lists(room - 1);
        let fitted = lists(room);

        // Then the first refuses, and the second gives each file the list of its directory, as
        // the walk gives back its key, its list and its lookup tables before it maps the files
        assert!(tight.is_none());
        let (_, _, of_files) = fitted.unwrap_or_else(|| panic!("the lists fit"));
        assert_eq!(of_files, [0; 1024]);
    }

    fn least_room(mut most: usize, fits: impl Fn(usize) -> bool) -> usize {
        let mut least = 0;
        while least < most {
            let room = usize::midpoint(least, most);
            if fits(room) {
                most = room;
            } else {
                least = room + 1;
            }
        }
        least
    }

    fn steps_of_six_exits(out: impl Fn() -> Steps) -> (usize, usize, usize) {
        let rules = Rules::of("/**a**a**a**a**a**a**z @o\n".to_owned(), LIMITS);
        let matcher = &whole(&rules).matcher;
        let (state, positions) = matcher
            .states
            .iter()
            .enumerate()
            .max_by_key(|(_, at)| at.tokens.len())
            .map(|(state, at)| (narrow(state), at.tokens.len() + 1))
            .expect("a state that reads tokens");
        let step = |room: usize| {
            let (mut out, mut room) = (out(), room);
            let name = "aaaaaa";
            let stepped = matcher.step_on(&rules.text, (state, 0), name, (&mut out, &mut room));
            stepped.map(|()| out.len())
        };
        let added = step(1 << 20).expect("no bound") - out().len();
        (
            added,
            least_room(1 << 20, |room| step(room).is_some()),
            positions,
        )
    }

    #[test]
    fn a_step_takes_room_for_its_output_after_it_gives_back_its_position_lists() {
        // Given the state that reads the whole rule `/**a**a**a**a**a**a**z` token by token, whose
        // 6 later `**` can each leave a name of `a`s, and an output list of 64 steps in 64 slots
        let full = || (0..64).map(|n| (n, n)).collect();

        // When the state steps through the name `aaaaaa`, without a bound and in the least room
        // it fits
        let (added, least, _) = steps_of_six_exits(full);

        // Then it adds the 6 exits it crosses to the output, and it needs room for the 128 new
        // output slots and the 8 slots of its 6 exits only, not for its two lists of positions
        assert_eq!(added, 6);
        assert_eq!(
            least,
            size_of::<[(u32, u32); 128]>() + size_of::<[u32; 8]>()
        );
    }

    #[test]
    fn a_step_takes_room_for_its_exits_after_it_gives_back_its_next_positions() {
        // Given the state that reads the whole rule `/**a**a**a**a**a**a**z` token by token, whose
        // 6 later `**` can each leave a name of `a`s, and an empty output list of 6 slots
        let roomy = || Vec::with_capacity(6);

        // When the state steps through the name `aaaaaa`, without a bound and in the least room
        // it fits
        let (added, least, positions) = steps_of_six_exits(roomy);

        // Then it adds the 6 exits it crosses, and it needs room for its two lists of positions
        // only, as its 6 exits grow into 4 and then 8 slots in the room its next positions give
        // back
        assert_eq!(added, 6);
        assert_eq!(least, 2 * positions * size_of::<u32>());
    }

    #[test]
    fn a_union_that_grows_its_group_list_and_its_table_takes_room_for_one_list_at_a_time() {
        // Given groups of a head and 3 unions, whose list of 4 groups and table of 3 unions are
        // full, and a fourth union of 2 groups
        let fresh = || {
            let mut groups = Groups::new(&[]);
            groups.push(Group::Head(0));
            for n in 1..4 {
                groups
                    .union(&mut vec![0, n], &mut (1 << 30))
                    .expect("no bound");
            }
            groups
        };
        let room = 4 * size_of::<Group>()
            + 2 * 2 * size_of::<u32>()
            + slot_bytes(4, size_of::<(Box<[u32]>, u32)>());

        // When the union is made in one byte less than its 4 new group slots, the 2 copies of
        // its groups and a table of 8 slots beside the old one hold, and then in that room
        let (mut less, mut fits) = (room - 1, room);
        let tight = fresh().union(&mut vec![0, 4], &mut less);
        let fitted = fresh().union(&mut vec![0, 4], &mut fits);

        // Then the first refuses and the second makes a new group, as the old group list is
        // given back before the table grows
        assert_eq!((tight, fitted), (None, Some(4)));
    }

    fn deep_files() -> Vec<String> {
        let dirs = "d/".repeat(50);
        (0..4096).map(|f| format!("{dirs}f{f}")).collect()
    }

    fn tree_bytes(paths: &[impl AsRef<str>]) -> usize {
        let ((nodes, ..), tree) = trie(paths, usize::MAX).expect("no bound");
        tree + nodes.len() * WALK_NODE
    }

    #[test]
    fn a_tree_of_files_under_shared_directories_holds_only_the_lists_it_keeps() {
        // Given 4096 files under the same 50 nested directories, 208896 segments in all
        let paths = deep_files();

        // When the tree of the paths is built without a bound
        let ((nodes, children, files), tree) = trie(&paths, usize::MAX).expect("no bound");

        // Then it holds a node for each directory and file once, and takes room for its lists
        // but not for the table that found its nodes
        assert_eq!((nodes.len(), files.len()), (1 + 50 + 4096, 4096));
        let kids: usize = children.iter().map(list_bytes).sum();
        assert_eq!(
            tree,
            list_bytes(&nodes) + list_bytes(&children) + kids + list_bytes(&files)
        );

        // And a build in the room of its lists and of one more list of its nodes, more than the
        // old list that any of its growths holds beside them, stops, as the table of 4096 paths
        // also holds room while the tree grows
        assert!(trie(&paths, tree + list_bytes(&nodes)).is_none());
    }

    #[test]
    fn a_walk_over_files_under_shared_directories_takes_room_for_the_nodes_of_its_tree() {
        // Given a rule of all files, and 4096 files under the same 50 nested directories, whose
        // 208896 segments are 4147 nodes of a tree
        let rules = Rules::of("* @o\n".to_owned(), LIMITS);
        let paths = deep_files();

        // When the walk runs within 4 MiB
        let walked = whole(&rules).matcher.walk(&rules.text, &paths, 4 << 20);

        // Then it ends
        assert!(walked.is_ok());
    }
}

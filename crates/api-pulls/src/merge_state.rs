use std::collections::{HashMap, HashSet};
use std::hash::BuildHasher as _;
use std::ops::Range;
use std::sync::Arc;

use foldhash::fast::FixedState;

use hubdouble_api_gitdata::branch_rules::{self, CheckResults, MergeMethod, RequiredChecks, Via};
use hubdouble_api_gitdata::codeowners::{self, Reach};
use hubdouble_git::{Ancestry, Git, GitError, ObjectId, RefChange};
use hubdouble_model::{ApiError, Issue, IssueState, Pull};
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
    Classes(Classes),
    Paths(Box<[Box<str>]>),
}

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
        match *self.index {
            OwnerIndex::Fixed(_) => self,
            OwnerIndex::Classes(_) => Owners {
                rules: None,
                ..self
            },
            OwnerIndex::Paths(_) => Owners {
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
    )
}

impl OwnerIndex {
    fn groups(&self, rules: Option<&Rules>, who: &impl codeowners::Owners) -> Vec<Vec<String>> {
        match (self, rules) {
            (Self::Fixed(groups), _) => groups.to_vec(),
            (Self::Classes(classes), _) => classes.groups(who),
            (Self::Paths(paths), Some(rules)) => rules.groups(paths, who),
            (Self::Paths(_), None) => Vec::new(),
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
    fn new(heads: usize) -> Self {
        Self {
            heads: Vec::new(),
            place: vec![UNSEEN; heads],
            class: Vec::new(),
            runs: Vec::new(),
            parent: Vec::new(),
            marks: Vec::new(),
            touched: Vec::new(),
        }
    }

    fn open(&mut self, run: (u32, u32), parent: u32) -> u32 {
        let id = narrow(self.runs.len());
        self.runs.push(run);
        self.parent.push(parent);
        self.marks.push(0);
        id
    }

    fn refine(&mut self, covering: &[usize], out: &mut Vec<u32>) {
        out.clear();
        let fresh = narrow(self.heads.len());
        for &head in covering {
            let Some(spot) = self.place.get_mut(head) else {
                continue;
            };
            let at = *spot;
            if at == UNSEEN {
                *spot = narrow(self.heads.len());
                self.heads.push(narrow(head));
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
            if let Some(spot) = self.place.get_mut(head) {
                *spot = to;
            }
        }
        let end = narrow(self.heads.len());
        if end > fresh {
            let id = self.open((fresh, end), UNSEEN);
            self.class.resize(end as usize, id);
            out.push(id);
        }
        let mut touched = std::mem::take(&mut self.touched);
        for &class in &touched {
            let (Some(mark), Some(run)) = (
                self.marks.get_mut(class as usize).map(std::mem::take),
                self.runs.get_mut(class as usize),
            ) else {
                continue;
            };
            if run.0 + mark == run.1 {
                out.push(class);
                continue;
            }
            let split = (run.0, run.0 + mark);
            run.0 += mark;
            let id = self.open(split, class);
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
    }

    fn children(&self) -> (Vec<u32>, Vec<u32>) {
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
        (kids, ends)
    }

    fn classes(&self) -> impl Iterator<Item = &[u32]> {
        self.runs.iter().map(|&(start, end)| {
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

fn run<'i, T>(items: &'i [T], ends: &[u32], i: usize) -> &'i [T] {
    let start = i
        .checked_sub(1)
        .and_then(|before| ends.get(before))
        .map_or(0, |&end| end as usize);
    let end = ends.get(i).map_or(start, |&end| end as usize);
    items.get(start..end).unwrap_or_default()
}

impl Classes {
    fn of(rules: &Rules, paths: &[String], limit: usize) -> Option<Self> {
        let mut parts = Partition::new(rules.all.len());
        let (mut records, mut record_ends, mut times, mut list) =
            (Vec::new(), Vec::new(), Vec::new(), Vec::new());
        let mut bytes = 0;
        for path in paths {
            parts.refine(&rules.covering(path), &mut list);
            if list.is_empty() {
                continue;
            }
            records.extend_from_slice(&list);
            record_ends.push(narrow(records.len()));
            times.push(narrow(parts.runs.len()));
            bytes += (list.len() + 2) * size_of::<u32>();
            if bytes > limit {
                return None;
            }
        }
        let (kids, kid_ends) = parts.children();
        let (mut lists, mut list_ends, mut stack) = (Vec::new(), Vec::new(), Vec::new());
        let mut known: HashSet<Box<[u32]>, FixedState> = HashSet::default();
        for (i, &time) in times.iter().enumerate() {
            list.clear();
            for &class in run(&records, &record_ends, i) {
                list.push(class);
                let all = run(&kids, &kid_ends, class as usize);
                let later = all.partition_point(|&kid| kid < time);
                stack.extend_from_slice(all.get(later..).unwrap_or_default());
            }
            while let Some(class) = stack.pop() {
                list.push(class);
                stack.extend_from_slice(run(&kids, &kid_ends, class as usize));
            }
            list.sort_unstable();
            if known.contains(list.as_slice()) {
                continue;
            }
            bytes += (list.len() + 1) * size_of::<u32>();
            if bytes > limit {
                return None;
            }
            known.insert(list.as_slice().into());
            lists.extend_from_slice(&list);
            list_ends.push(narrow(lists.len()));
        }
        drop((known, records, record_ends, times, kids, kid_ends));
        let mut interned: HashMap<Vec<&str>, u32, FixedState> = HashMap::default();
        let mut owners: Vec<Box<[Box<str>]>> = Vec::new();
        let (mut chains, mut chain_ends, mut stamps, mut copies) =
            (Vec::new(), Vec::new(), Vec::new(), Vec::new());
        for (class, heads) in (1_u32..).zip(parts.classes()) {
            copies.clear();
            copies.extend(
                heads
                    .iter()
                    .flat_map(|&head| rules.newest_first(head as usize)),
            );
            copies.sort_unstable_by(|a, b| b.cmp(a));
            for &i in &copies {
                let Some(line) = rules.line(i).filter(codeowners::Line::has_valid_pattern) else {
                    continue;
                };
                let names: Vec<&str> = line.owners.iter().map(|&(_, name)| name).collect();
                let always = names.is_empty();
                let id = *interned.entry(names).or_insert_with_key(|names| {
                    bytes += size_of::<Box<[Box<str>]>>()
                        + names
                            .iter()
                            .map(|name| name.len() + size_of::<Box<str>>())
                            .sum::<usize>();
                    owners.push(names.iter().map(|&name| name.into()).collect());
                    narrow(owners.len() - 1)
                });
                stamps.resize(owners.len(), 0);
                if stamps.get(id as usize) == Some(&class) {
                    continue;
                }
                if let Some(stamp) = stamps.get_mut(id as usize) {
                    *stamp = class;
                }
                chains.push((narrow(i), id));
                bytes += size_of::<(u32, u32)>();
                if always {
                    break;
                }
            }
            chain_ends.push(narrow(chains.len()));
            bytes += size_of::<u32>();
            if bytes > limit {
                return None;
            }
        }
        Some(Self {
            owners: owners.into(),
            chains: chains.into(),
            chain_ends: chain_ends.into(),
            lists: lists.into(),
            list_ends: list_ends.into(),
        })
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
    histories: HashMap<(i64, ObjectId), Ancestry>,
    push: Option<BasePush>,
}

struct Rule {
    number: u32,
    raw: Range<u32>,
    pattern: Range<u32>,
    next: Option<u32>,
    before: Option<u32>,
    last: u32,
}

const ROOT: u8 = 0;
const NAME: u8 = 1;
const ENDS: u8 = 2;
const HOLDS: u8 = 3;
const FRAGMENT: usize = 8;

struct Rules {
    text: String,
    all: Vec<Rule>,
    first: HashMap<u64, u32, FixedState>,
    ends: Vec<usize>,
    holds: Vec<usize>,
    any: Vec<usize>,
}

impl PartialEq for Rules {
    fn eq(&self, other: &Self) -> bool {
        self.text == other.text
    }
}

impl Eq for Rules {}

impl Rules {
    fn of(text: String) -> Self {
        let kept = newest_copies(&text);
        let rules = kept.iter().filter(|&&keep| keep).count();
        let mut all: Vec<Rule> = Vec::with_capacity(rules);
        let mut first: HashMap<u64, u32, FixedState> =
            HashMap::with_capacity_and_hasher(rules, FixedState::default());
        let (mut ends, mut holds, mut any, mut wild) =
            (Vec::new(), Vec::new(), Vec::new(), Vec::new());
        let mut head_of: HashMap<&str, u32, FixedState> =
            HashMap::with_capacity_and_hasher(rules, FixedState::default());
        let spans = codeowners::spans(&text)
            .zip(kept)
            .filter_map(|(span, keep)| keep.then_some(span));
        for (number, raw, pattern, reach) in spans {
            let i = narrow(all.len());
            let (number, raw_at) = (narrow(number), narrow(raw.start)..narrow(raw.end));
            let pattern_at = narrow(pattern.start)..narrow(pattern.end);
            let same = text.get(pattern.clone()).unwrap_or_default();
            if let Some(head) = head_of
                .get(same)
                .and_then(|&head| all.get_mut(head as usize))
            {
                let before = Some(head.last);
                head.last = i;
                all.push(Rule {
                    number,
                    raw: raw_at,
                    pattern: pattern_at,
                    next: None,
                    before,
                    last: i,
                });
                continue;
            }
            head_of.insert(same, i);
            let next = match reach {
                Reach::Root(prefix) => first.insert(key_of(ROOT, prefix.as_bytes()), i),
                Reach::Name(name) => first.insert(key_of(NAME, name.as_bytes()), i),
                Reach::Ends(_) | Reach::Holds(_) => {
                    wild.push((i, pattern, reach));
                    None
                }
                Reach::Any => {
                    any.push(i as usize);
                    None
                }
            };
            all.push(Rule {
                number,
                raw: raw_at,
                pattern: pattern_at,
                next,
                before: None,
                last: i,
            });
        }
        let mut counts: HashMap<u64, u32, FixedState> = HashMap::with_hasher(FixedState::default());
        let (mut keys, mut options, mut chosen) = (Vec::new(), Vec::new(), Vec::new());
        for (i, pattern, reach) in wild {
            candidates(text.get(pattern).unwrap_or_default(), reach, &mut keys);
            let from = options.len();
            for &(kind, bytes) in &keys {
                let key = key_of(kind, bytes);
                *counts.entry(key).or_default() += 1;
                options.push((key, kind, bytes.len()));
            }
            chosen.push((i, from..options.len()));
        }
        for (i, range) in chosen {
            let Some(&(key, kind, len)) = options
                .get(range)
                .unwrap_or_default()
                .iter()
                .min_by_key(|&&(key, kind, _)| (counts.get(&key), kind, key))
            else {
                any.push(i as usize);
                continue;
            };
            match kind {
                ENDS => ends.push(len),
                HOLDS => holds.push(len),
                _ => {}
            }
            if let Some(rule) = all.get_mut(i as usize) {
                rule.next = first.insert(key, i);
            }
        }
        for lengths in [&mut ends, &mut holds] {
            lengths.sort_unstable();
            lengths.dedup();
        }
        Self {
            text,
            all,
            first,
            ends,
            holds,
            any,
        }
    }

    fn line(&self, i: usize) -> Option<codeowners::Line<'_>> {
        let rule = self.all.get(i)?;
        let line = codeowners::lines(self.text.get(wide(&rule.raw))?).next()?;
        Some(codeowners::Line {
            number: rule.number as usize,
            ..line
        })
    }

    fn newest_first(&self, head: usize) -> impl Iterator<Item = usize> + '_ {
        let mut at = self.all.get(head).map(|rule| rule.last as usize);
        std::iter::from_fn(move || {
            let i = at?;
            at = self
                .all
                .get(i)
                .and_then(|rule| rule.before)
                .map(|before| before as usize);
            Some(i)
        })
    }

    fn last_valid(&self, head: usize, who: &impl codeowners::Owners) -> Option<usize> {
        self.newest_first(head)
            .find(|&i| self.line(i).is_some_and(|line| line.is_valid(who)))
    }

    fn groups(&self, paths: &[Box<str>], who: &impl codeowners::Owners) -> Vec<Vec<String>> {
        let mut last_valid: HashMap<usize, Option<usize>, FixedState> = HashMap::default();
        let mut chosen: HashSet<usize, FixedState> = HashSet::default();
        let mut seen: HashSet<Vec<String>, FixedState> = HashSet::default();
        let mut groups: Vec<Vec<String>> = Vec::new();
        for path in paths {
            let Some(line) = self
                .covering(path)
                .into_iter()
                .filter_map(|head| {
                    *last_valid
                        .entry(head)
                        .or_insert_with(|| self.last_valid(head, who))
                })
                .max()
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

    fn covering(&self, path: &str) -> Vec<usize> {
        let bytes = path.as_bytes();
        let mut keys = Vec::new();
        let mut end = 0;
        for segment in path.split('/') {
            end += segment.len();
            keys.push(key_of(ROOT, bytes.get(..end).unwrap_or_default()));
            keys.push(key_of(NAME, segment.as_bytes()));
            for &len in self.ends.iter().take_while(|&&len| len <= end) {
                keys.push(key_of(ENDS, bytes.get(end - len..end).unwrap_or_default()));
            }
            end += 1;
        }
        for &len in self.holds.iter().take_while(|&&len| len <= bytes.len()) {
            keys.extend(
                (0..=bytes.len() - len)
                    .filter_map(|from| bytes.get(from..from + len))
                    .map(|run| key_of(HOLDS, run)),
            );
        }
        keys.sort_unstable();
        keys.dedup();
        let mut found = self.any.clone();
        for key in keys {
            self.chain(key, &mut found);
        }
        found.sort_unstable();
        found.dedup();
        let longest = path.split('/').map(str::len).max().unwrap_or_default();
        found.retain(|&i| {
            self.all.get(i).is_some_and(|rule| {
                let pattern = self.text.get(wide(&rule.pattern)).unwrap_or_default();
                let room = if pattern.trim_end_matches('/').contains('/') {
                    path.len()
                } else {
                    longest
                };
                literal_runs(pattern).map(str::len).sum::<usize>() <= room
                    && literal_runs(pattern).all(|run| path.contains(run))
                    && codeowners::covers(pattern, path)
            })
        });
        found
    }

    fn chain(&self, key: u64, out: &mut Vec<usize>) {
        let mut at = self.first.get(&key).copied();
        while let Some(i) = at {
            out.push(i as usize);
            at = self.all.get(i as usize).and_then(|rule| rule.next);
        }
    }
}

fn newest_copies(text: &str) -> Vec<bool> {
    let mut newest: HashMap<&str, usize, FixedState> = HashMap::default();
    let mut spans = 0;
    for (i, (_, raw, ..)) in codeowners::spans(text).enumerate() {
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

fn candidates<'t>(pattern: &'t str, reach: Reach<'t>, out: &mut Vec<(u8, &'t [u8])>) {
    out.clear();
    match reach {
        Reach::Ends(tail) => {
            let tail = tail.as_bytes();
            let fragment = tail.get(tail.len().saturating_sub(FRAGMENT)..);
            out.push((ENDS, fragment.unwrap_or_default()));
        }
        Reach::Holds(_) => {}
        Reach::Root(_) | Reach::Name(_) | Reach::Any => return,
    }
    let mut bounded = true;
    for segment in pattern.split('/').filter(|&segment| segment != "**") {
        if bounded && !segment.is_empty() && !segment.contains(['*', '?']) {
            out.push((NAME, segment.as_bytes()));
        }
        bounded = !segment.ends_with("**");
    }
    for run in literal_runs(pattern).map(str::as_bytes) {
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

fn literal_runs(pattern: &str) -> impl Iterator<Item = &str> {
    pattern
        .trim_end_matches('/')
        .trim_start_matches('/')
        .split(['*', '?'])
        .map(|run| run.strip_prefix('/').unwrap_or(run))
        .filter(|run| !run.is_empty())
}

fn key_of(kind: u8, name: &[u8]) -> u64 {
    FixedState::default().hash_one((kind, name))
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
            None => Arc::new(Rules::of(codeowners::text_of(tx, git, repo, blob)?)),
        };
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
    let index = match Classes::of(&rules, &paths, OWNER_INDEX_BYTES) {
        Some(classes) => OwnerIndex::Classes(classes),
        None => OwnerIndex::Paths(paths.into_iter().map(String::into_boxed_str).collect()),
    };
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

    #[test]
    fn the_rule_index_finds_every_rule_whose_pattern_covers_a_path() {
        // Given rules of each reach, also with wildcards first, a `**/` that can match no
        // directory, names of more than one byte and literal parts longer than the fragment
        // that the index keys them by, one of them cut inside a character, and wildcard rules
        // that share the end of their text or a literal segment, also after a `**/` that joins
        // its segment to the text before it, alone or followed by more `**/`, and patterns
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
        ];
        let text = patterns
            .iter()
            .enumerate()
            .fold(String::new(), |text, (i, p)| text + &format!("{p} @o{i}\n"));
        let rules = Rules::of(text);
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
        ];
        for path in paths {
            // When the index finds the rules of a path
            let mut found: Vec<usize> = rules
                .covering(path)
                .into_iter()
                .flat_map(|head| rules.newest_first(head))
                .collect();
            found.sort_unstable();

            // Then they are the rules whose pattern covers it
            let covered: Vec<usize> = (0..patterns.len())
                .filter(|&i| codeowners::covers(patterns[i], path))
                .collect();
            assert_eq!(found, covered, "{path}");
        }
    }

    #[test]
    fn only_the_last_copy_of_a_line_stays_in_the_index() {
        // Given copies of one line, beside a line of its pattern with other owners and a line
        // of another pattern
        let rules = Rules::of("* @a\n* @b\n* @a\ndocs/ @c\n* @a\n".to_owned());

        // When the index finds the rules of a path that every pattern covers
        let mut lines: Vec<usize> = rules
            .covering("docs/x.md")
            .into_iter()
            .flat_map(|head| rules.newest_first(head))
            .filter_map(|i| rules.line(i).map(|line| line.number))
            .collect();
        lines.sort_unstable();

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

    fn index_groups(rules: &Rules, paths: &[String], who: &Writers<'_>) -> [Vec<Vec<String>>; 2] {
        let Some(classes) = Classes::of(rules, paths, OWNER_INDEX_BYTES) else {
            panic!("the index passed its limit");
        };
        assert!(Classes::of(rules, paths, 0).is_none());
        let paths = OwnerIndex::Paths(paths.iter().map(|path| path.as_str().into()).collect());
        [classes.groups(who), paths.groups(Some(rules), who)]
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
            let rules = Rules::of(text.to_owned());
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
        for text in [format!("{shared}{own}"), format!("{own}{shared}")] {
            // When the index of the changed files is built
            let rules = Rules::of(text.clone());
            let Some(classes) = Classes::of(&rules, &paths, OWNER_INDEX_BYTES) else {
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
}

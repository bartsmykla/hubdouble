use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use hubdouble_model::{Account, ApiError, FieldError, Grant, Requirement, Scope};
use hubdouble_render::SimpleUser;
use hubdouble_rest::{Ctx, Registry, Reply};
use hubdouble_store::{Accounts, Table, Tx, TxMut};

use crate::users::{builtin, me};

const READ: Requirement = Requirement {
    any_of: &[Grant::read("followers")],
    all_of: &[],
    scope: Scope::User,
    scopes: &[],
};
const WRITE: Requirement = Requirement {
    any_of: &[Grant::write("followers")],
    all_of: &[],
    scope: Scope::User,
    scopes: &["user:follow"],
};

pub(crate) fn register(registry: &mut Registry) {
    registry.handle(
        "users/list-followers-for-user",
        Requirement::public(),
        followers_of_user,
    );
    registry.handle(
        "users/list-following-for-user",
        Requirement::public(),
        following_of_user,
    );
    registry.handle(
        "users/check-following-for-user",
        Requirement::public(),
        user_follows,
    );
    registry.handle("users/list-followers-for-authenticated-user", READ, mine);
    registry.handle("users/list-followed-by-authenticated-user", READ, followed);
    registry.handle(
        "users/check-person-is-followed-by-authenticated",
        READ,
        i_follow,
    );
    registry.handle("users/follow", WRITE, follow);
    registry.handle("users/unfollow", WRITE, unfollow);
}

/// Who follows whom, by account ID in both directions. GitHub lists followers and followed
/// accounts in account ID order, which a set of IDs keeps.
#[derive(Clone, Default)]
pub(crate) struct Follows {
    following: BTreeMap<i64, BTreeSet<i64>>,
    followers: BTreeMap<i64, BTreeSet<i64>>,
}

impl Table for Follows {}

impl Follows {
    pub(crate) fn following(&self, id: i64) -> impl Iterator<Item = i64> + '_ {
        self.following.get(&id).into_iter().flatten().copied()
    }

    pub(crate) fn followers(&self, id: i64) -> impl Iterator<Item = i64> + '_ {
        self.followers.get(&id).into_iter().flatten().copied()
    }

    pub(crate) fn following_count(&self, id: i64) -> usize {
        self.following.get(&id).map_or(0, BTreeSet::len)
    }

    pub(crate) fn followers_count(&self, id: i64) -> usize {
        self.followers.get(&id).map_or(0, BTreeSet::len)
    }

    fn follows(&self, follower: i64, target: i64) -> bool {
        self.following
            .get(&follower)
            .is_some_and(|set| set.contains(&target))
    }

    fn add(&mut self, follower: i64, target: i64) {
        self.following.entry(follower).or_default().insert(target);
        self.followers.entry(target).or_default().insert(follower);
    }

    fn remove(&mut self, follower: i64, target: i64) {
        drop_from(&mut self.following, follower, target);
        drop_from(&mut self.followers, target, follower);
    }

    fn forget(&mut self, id: i64) {
        for target in self.following.remove(&id).unwrap_or_default() {
            drop_from(&mut self.followers, target, id);
        }
        for follower in self.followers.remove(&id).unwrap_or_default() {
            drop_from(&mut self.following, follower, id);
        }
    }
}

fn drop_from(map: &mut BTreeMap<i64, BTreeSet<i64>>, key: i64, member: i64) {
    if let Some(set) = map.get_mut(&key) {
        set.remove(&member);
        if set.is_empty() {
            map.remove(&key);
        }
    }
}

pub(crate) fn forget(tx: &mut TxMut<'_>, id: i64) {
    let follows = tx.table::<Follows>();
    if follows.following_count(id) > 0 || follows.followers_count(id) > 0 {
        tx.table_mut::<Follows>().get_mut().forget(id);
    }
}

fn named<'t>(tx: &'t Tx, login: &str) -> Result<&'t Arc<Account>, ApiError> {
    tx.table::<Accounts>()
        .by_login(login)
        .ok_or_else(ApiError::not_found)
}

fn page(ctx: &Ctx<'_>, ids: impl Iterator<Item = i64>) -> Result<Reply, ApiError> {
    let accounts = ctx.tx().table::<Accounts>();
    let listed: Vec<&Arc<Account>> = ids.filter_map(|id| accounts.get(id)).collect();
    ctx.page(&listed, |a| SimpleUser::new(ctx.urls(), a))
}

/// The ID of the account whose list is read: a row, or an account GitHub always has, which
/// follows nobody and has no follower here.
fn listed(tx: &Tx, login: &str) -> Result<i64, ApiError> {
    if let Some(account) = tx.table::<Accounts>().by_login(login) {
        return Ok(account.id);
    }
    builtin(tx, |a| a.login.eq_ignore_ascii_case(login))
        .map(|a| a.id)
        .ok_or_else(ApiError::not_found)
}

fn followers_of_user(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let id = listed(ctx.tx(), ctx.param("username")?)?;
    page(ctx, ctx.tx().table::<Follows>().followers(id))
}

fn following_of_user(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let id = listed(ctx.tx(), ctx.param("username")?)?;
    page(ctx, ctx.tx().table::<Follows>().following(id))
}

fn mine(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let id = me(ctx)?.id;
    page(ctx, ctx.tx().table::<Follows>().followers(id))
}

fn followed(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let id = me(ctx)?.id;
    page(ctx, ctx.tx().table::<Follows>().following(id))
}

fn answer(follows: bool) -> Result<Reply, ApiError> {
    if follows {
        Ok(Reply::empty())
    } else {
        Err(ApiError::not_found())
    }
}

fn user_follows(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let tx = ctx.tx();
    let follower = named(tx, ctx.param("username")?)?.id;
    let target = named(tx, ctx.param("target_user")?)?.id;
    answer(tx.table::<Follows>().follows(follower, target))
}

fn i_follow(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let follower = me(ctx)?.id;
    let target = named(ctx.tx(), ctx.param("username")?)?.id;
    answer(ctx.tx().table::<Follows>().follows(follower, target))
}

fn follow(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let follower = me(ctx)?.id;
    let target = named(ctx.tx(), ctx.param("username")?)?.id;
    if target == follower {
        return Err(
            ApiError::unprocessable("Validation Failed").with_error(FieldError {
                resource: "Follow".to_owned(),
                field: "username".to_owned(),
                code: "invalid".to_owned(),
                message: None,
                value: None,
            }),
        );
    }
    let tx = ctx.tx_mut()?;
    if !tx.table::<Follows>().follows(follower, target) {
        tx.table_mut::<Follows>().get_mut().add(follower, target);
    }
    Ok(Reply::empty())
}

fn unfollow(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let follower = me(ctx)?.id;
    let target = named(ctx.tx(), ctx.param("username")?)?.id;
    let tx = ctx.tx_mut()?;
    if tx.table::<Follows>().follows(follower, target) {
        tx.table_mut::<Follows>().get_mut().remove(follower, target);
    }
    Ok(Reply::empty())
}

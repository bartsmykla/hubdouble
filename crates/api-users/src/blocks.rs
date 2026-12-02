use std::collections::{BTreeMap, BTreeSet};

use hubdouble_model::{ApiError, FieldError, Grant, Requirement, Scope, Timestamp};
use hubdouble_render::SimpleUser;
use hubdouble_rest::{Ctx, Registry, Reply};
use hubdouble_store::{Accounts, Table, Tx, TxMut};

use crate::followers;
use crate::users::me;

const READ: Requirement = Requirement {
    any_of: &[Grant::read("blocking")],
    all_of: &[],
    scope: Scope::User,
    scopes: &["user"],
};
const WRITE: Requirement = Requirement {
    any_of: &[Grant::write("blocking")],
    all_of: &[],
    scope: Scope::User,
    scopes: &["user"],
};

pub(crate) fn register(registry: &mut Registry) {
    registry.handle("users/list-blocked-by-authenticated-user", READ, list);
    registry.handle("users/check-blocked", READ, check);
    registry.handle("users/block", WRITE, block);
    registry.handle("users/unblock", WRITE, unblock);
}

#[derive(Clone, Default)]
pub(crate) struct Blocks {
    sets: BTreeMap<i64, BTreeSet<i64>>,
}

impl Table for Blocks {}

impl Blocks {
    pub(crate) fn blocks(&self, owner: i64, target: i64) -> bool {
        self.sets
            .get(&owner)
            .is_some_and(|set| set.contains(&target))
    }

    fn of(&self, owner: i64) -> impl Iterator<Item = i64> + '_ {
        self.sets.get(&owner).into_iter().flatten().copied()
    }

    fn names(&self, id: i64) -> bool {
        self.sets.contains_key(&id) || self.sets.values().any(|set| set.contains(&id))
    }

    fn add(&mut self, owner: i64, target: i64) {
        self.sets.entry(owner).or_default().insert(target);
    }

    fn remove(&mut self, owner: i64, target: i64) {
        if let Some(set) = self.sets.get_mut(&owner) {
            set.remove(&target);
            if set.is_empty() {
                self.sets.remove(&owner);
            }
        }
    }

    fn forget(&mut self, id: i64) {
        self.sets.remove(&id);
        self.sets.retain(|_, set| {
            set.remove(&id);
            !set.is_empty()
        });
    }
}

pub(crate) fn forget(tx: &mut TxMut<'_>, id: i64) {
    if tx.table::<Blocks>().names(id) {
        tx.table_mut::<Blocks>().get_mut().forget(id);
    }
}

fn named(ctx: &Ctx<'_>) -> Result<i64, ApiError> {
    ctx.tx()
        .table::<Accounts>()
        .by_login(ctx.param("username")?)
        .map(|a| a.id)
        .ok_or_else(ApiError::not_found)
}

fn list(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let owner = me(ctx)?.id;
    let tx = ctx.tx();
    let accounts = tx.table::<Accounts>();
    let listed: Vec<i64> = tx.table::<Blocks>().of(owner).collect();
    ctx.page(&listed, |id| {
        SimpleUser::new(ctx.urls(), accounts.author(*id))
    })
}

fn check(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let owner = me(ctx)?.id;
    let target = named(ctx)?;
    if ctx.tx().table::<Blocks>().blocks(owner, target) {
        Ok(Reply::empty())
    } else {
        Err(ApiError::not_found())
    }
}

/// Blocks an account for a user, and ends the follow that the blocked account has of the user,
/// as GitHub documents for a block.
pub(crate) fn add(
    tx: &mut TxMut<'_>,
    owner: i64,
    target: i64,
    now: Timestamp,
) -> Result<(), ApiError> {
    if owner == target {
        return Err(
            ApiError::unprocessable("Validation Failed").with_error(FieldError {
                resource: "UserBlock".to_owned(),
                field: "username".to_owned(),
                code: "invalid".to_owned(),
                message: None,
                value: None,
            }),
        );
    }
    if !tx.table::<Blocks>().blocks(owner, target) {
        tx.table_mut::<Blocks>().get_mut().add(owner, target);
    }
    followers::end(tx, target, owner, now);
    Ok(())
}

pub(crate) fn blocks(tx: &Tx, owner: i64, target: i64) -> bool {
    tx.table::<Blocks>().blocks(owner, target)
}

fn block(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let owner = me(ctx)?.id;
    let target = named(ctx)?;
    if blocks(ctx.tx(), owner, target) {
        return Err(ApiError::unprocessable(
            "Blocked user has already been blocked",
        ));
    }
    let now = ctx.now();
    add(ctx.tx_mut()?, owner, target, now)?;
    Ok(Reply::empty())
}

fn unblock(ctx: &mut Ctx<'_>) -> Result<Reply, ApiError> {
    let owner = me(ctx)?.id;
    let target = named(ctx)?;
    let tx = ctx.tx_mut()?;
    if tx.table::<Blocks>().blocks(owner, target) {
        tx.table_mut::<Blocks>().get_mut().remove(owner, target);
    }
    Ok(Reply::empty())
}

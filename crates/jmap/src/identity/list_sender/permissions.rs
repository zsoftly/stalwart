/*
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use super::fresh_object;
use common::{
    Server,
    auth::{AccessToken, Permissions, PermissionsGroup, permissions::BuildPermissions},
};
use registry::schema::{
    enums::Permission,
    structs::{Permissions as Overrides, Role, UserAccount, UserRoles},
};
use std::{collections::HashSet, future::Future};
use types::id::Id;

pub(super) enum ListAccess {
    Send,
    Provision,
}

impl ListAccess {
    fn required(&self) -> &'static [Permission] {
        match self {
            Self::Send => &[Permission::EmailSend, Permission::JmapEmailSubmissionCreate],
            Self::Provision => &[
                Permission::Impersonate,
                Permission::SysMailingListGet,
                Permission::SysMailingListUpdate,
            ],
        }
    }

    pub(super) fn token_allows(&self, token: &AccessToken) -> bool {
        #[cfg(feature = "enterprise")]
        if token.tenant_id().is_some() {
            return false;
        }
        self.required().iter().all(|&p| token.has_permission(p))
    }

    fn active(&self, rights: &Permissions) -> bool {
        rights.get(Permission::Authenticate as usize)
            && self.required().iter().all(|&p| rights.get(p as usize))
    }

    fn permits(&self, user: &UserAccount, mut inherited: PermissionsGroup) -> bool {
        // A disabled account can retain explicit overrides. Require the
        // standard active role and its rights independently of the overrides.
        if !matches!(
            (self, &user.roles),
            (Self::Send, UserRoles::User) | (Self::Provision, UserRoles::Admin)
        ) || !self.active(&inherited.finalize_as_ref())
        {
            return false;
        }
        match &user.permissions {
            Overrides::Inherit => return true,
            Overrides::Merge(extra) => inherited.union(&PermissionsGroup::from(extra)),
            Overrides::Replace(extra) => inherited = PermissionsGroup::from(extra),
        }
        self.active(&inherited.finalize())
    }

    pub(super) async fn allows(&self, server: &Server, user: &UserAccount) -> trc::Result<bool> {
        #[cfg(feature = "enterprise")]
        if user.member_tenant_id.is_some() {
            return Ok(false);
        }
        let security = &server.core.network.security;
        let ids = match self {
            Self::Send => security.default_role_ids_user.as_slice(),
            Self::Provision => security.default_role_ids_admin.as_slice(),
        };
        let rights = inherited_permissions(ids, |id| fresh_object::<Role>(server, id)).await?;
        Ok(rights.is_some_and(|rights| self.permits(user, rights)))
    }
}

// Walk the full graph for each authorization. A cached parent can still grant
// a removed permission after an administrator edits an inherited role.
async fn inherited_permissions<F>(
    ids: &[Id],
    load: impl Fn(Id) -> F,
) -> trc::Result<Option<PermissionsGroup>>
where
    F: Future<Output = trc::Result<Option<Role>>>,
{
    let mut rights = PermissionsGroup::default();
    let mut pending = ids.to_vec();
    let mut visited = HashSet::new();
    while let Some(id) = pending.pop() {
        if !visited.insert(id) {
            continue;
        }
        let Some(role) = load(id).await? else {
            return Ok(None);
        };
        #[cfg(feature = "enterprise")]
        if role.member_tenant_id.is_some() {
            return Ok(None);
        }
        rights.union(&PermissionsGroup {
            enabled: Permissions::from_permission(role.enabled_permissions.as_slice()),
            disabled: Permissions::from_permission(role.disabled_permissions.as_slice()),
            merge: false,
        });
        pending.extend(role.role_ids);
    }
    Ok(Some(rights))
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::FutureExt;
    use registry::schema::structs::PermissionsList;
    use std::future::ready;

    fn rights(access: ListAccess) -> PermissionsList {
        let mut rights = PermissionsList::default();
        rights.enabled_permissions.push(Permission::Authenticate);
        for permission in access.required() {
            rights.enabled_permissions.push(*permission);
        }
        rights
    }

    #[test]
    fn inactive_principal_cannot_keep_access_via_merge_or_replace() {
        let default_rights = rights(ListAccess::Send);
        for overrides in [
            Overrides::Merge(default_rights.clone()),
            Overrides::Replace(default_rights.clone()),
        ] {
            let mut user = UserAccount {
                roles: UserRoles::User,
                permissions: overrides,
                ..Default::default()
            };
            let inherited = PermissionsGroup::from(&default_rights);
            assert!(ListAccess::Send.permits(&user, inherited.clone()));
            for permission in [
                Permission::Authenticate,
                Permission::EmailSend,
                Permission::JmapEmailSubmissionCreate,
            ] {
                let mut disabled = inherited.clone();
                disabled.disabled.set(permission as usize);
                assert!(!ListAccess::Send.permits(&user, disabled));
            }
            user.roles = UserRoles::Custom(Default::default());
            assert!(!ListAccess::Send.permits(&user, inherited));
        }
    }

    #[test]
    fn generation_requires_an_active_admin_and_all_permissions() {
        let mut admin = UserAccount {
            roles: UserRoles::Admin,
            ..Default::default()
        };
        let permissions = PermissionsGroup::from(rights(ListAccess::Provision));
        assert!(ListAccess::Provision.permits(&admin, permissions.clone()));
        for permission in ListAccess::Provision.required() {
            let mut restricted = permissions.clone();
            restricted.enabled.clear(*permission as usize);
            assert!(!ListAccess::Provision.permits(&admin, restricted));
        }
        assert!(!ListAccess::Provision.token_allows(&AccessToken::default()));
        admin.permissions = Overrides::Replace(Default::default());
        assert!(!ListAccess::Provision.permits(&admin, permissions.clone()));
        admin.permissions = Overrides::Inherit;
        admin.roles = UserRoles::User;
        assert!(!ListAccess::Provision.permits(&admin, permissions.clone()));
        admin.roles = UserRoles::Custom(Default::default());
        assert!(!ListAccess::Provision.permits(&admin, permissions));
    }

    #[test]
    fn inherited_role_changes_take_effect_even_across_cycles() {
        let root = Id::from(1u32);
        let parent = Id::from(2u32);
        let mut role = Role::default();
        role.role_ids.push(parent);
        let mut inherited = Role {
            enabled_permissions: rights(ListAccess::Send).enabled_permissions,
            ..Default::default()
        };
        inherited.role_ids.push(root);
        let read = |parent_role: Option<Role>| {
            inherited_permissions(&[root], |id| {
                ready(Ok(if id == root {
                    Some(role.clone())
                } else {
                    parent_role.clone()
                }))
            })
            .now_or_never()
            .unwrap()
            .unwrap()
        };
        let user = UserAccount {
            roles: UserRoles::User,
            ..Default::default()
        };
        let before = read(Some(inherited.clone())).unwrap();
        assert!(ListAccess::Send.permits(&user, before));
        inherited.disabled_permissions.push(Permission::EmailSend);
        assert!(!ListAccess::Send.permits(&user, read(Some(inherited)).unwrap()));
        assert!(read(None).is_none());
    }
}

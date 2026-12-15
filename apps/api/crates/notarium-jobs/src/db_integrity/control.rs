//! SQLite and logical backups share the same Control row types and pass
//! order. Keep only fixed-size witnesses for links outside the SQL schema.
//! The importer can resume transitions, but a backup must capture a settled cut.

use super::*;
use notarium_core::{auth::SpaceKind, ids::ContentDigest, receipt::ChangeCursor};

// Backup checks Control first, whereas fsck reads Canonical first. Compare
// the same immutable facts in either order. Commands can expire and some
// Spaces have no retained operation. Ownership of a Shared Space can change.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum SpaceIdentity {
    Instance,
    Personal(blake3::Hash),
    Shared,
}

impl SpaceIdentity {
    pub(crate) fn canonical(kind: &str, owner: &str) -> Result<Self, PortError> {
        match kind {
            "instance" => Ok(Self::Instance),
            "personal" => Ok(Self::Personal(blake3::hash(owner.as_bytes()))),
            "shared" => Ok(Self::Shared),
            _ => Err(invalid(ValidationReason::InvalidArchive)),
        }
    }

    pub(crate) fn from_control(kind: SpaceKind, owner: &PrincipalId) -> Self {
        match kind {
            SpaceKind::Instance => Self::Instance,
            SpaceKind::Personal => Self::Personal(blake3::hash(owner.as_str().as_bytes())),
            SpaceKind::Shared => Self::Shared,
        }
    }
}

#[derive(Clone, Default)]
pub(crate) struct SpaceIdentities(Vec<Option<SpaceIdentity>>);

impl SpaceIdentities {
    /// Both readers use the ordered Canonical cut, bounded by MAX_BACKUP_SPACES.
    pub(crate) fn observe(
        &mut self,
        index: usize,
        identity: SpaceIdentity,
    ) -> Result<(), PortError> {
        if index >= self.0.len() {
            crate::backup_format::check_history_count(index + 1)?;
            self.0.resize(index + 1, None);
        }
        if self.0[index]
            .replace(identity)
            .is_some_and(|previous| previous != identity)
        {
            return Err(invalid(ValidationReason::InvalidArchive));
        }
        Ok(())
    }

    pub(crate) fn get(&self, index: usize) -> Option<SpaceIdentity> {
        self.0.get(index).copied().flatten()
    }
}

fn history_index(histories: &[ChangeCursor], space_id: &str) -> Result<usize, PortError> {
    histories
        .binary_search_by(|cursor| cursor.scope.space_id.as_str().cmp(space_id))
        .map_err(|_| invalid(ValidationReason::InvalidArchive))
}

impl Partition<'_> {
    pub(crate) fn control_links(
        &mut self,
        row: TargetRecord,
        histories: &[ChangeCursor],
        identities: &mut SpaceIdentities,
    ) -> Result<(), PortError> {
        use TargetRecord::*;
        if self.full {
            return Ok(());
        }
        self.control_agents(&row)?;
        match &row {
            SpaceAdmission {
                space_id,
                state,
                revision,
                admission_epoch,
            } => {
                if !matches!(state.as_str(), "active" | "archived") {
                    return Err(invalid(ValidationReason::InvalidArchive));
                }
                let index = history_index(histories, space_id)?;
                if let Some(canonical_identity) = identities.get(index) {
                    match canonical_identity {
                        SpaceIdentity::Instance => {
                            self.domain_key("instance", &[space_id], &[], REQUIRED);
                        }
                        SpaceIdentity::Personal(owner_hash) => {
                            self.domain_key(
                                "personal_owner",
                                &[space_id],
                                owner_hash.as_bytes(),
                                REQUIRED,
                            );
                        }
                        SpaceIdentity::Shared => {
                            self.domain_key("special_space", &[space_id], &[], FORBIDDEN);
                        }
                    }
                }
                self.domain_key("admission", &[space_id], &[], PRESENT);
                if state == "active" {
                    self.domain_key("member_or_instance", &[space_id], &[], REQUIRED);
                    if *revision == 0 && *admission_epoch == 0 {
                        self.domain_key("instance_admission", &[space_id], &[], PRESENT);
                    }
                }
            }
            InstanceSpace { space_id, .. } => {
                let index = history_index(histories, space_id)?;
                identities.observe(index, SpaceIdentity::Instance)?;
                self.domain_key("member_or_instance", &[space_id], &[], PRESENT);
                self.domain_key("instance_admission", &[space_id], &[], REQUIRED);
                self.domain_key("instance", &[space_id], &[], PRESENT);
                self.domain_key("special_space", &[space_id], &[], PRESENT);
                self.domain_key("non_instance", &[space_id], &[], FORBIDDEN);
            }
            SpaceMembers { space_id, .. } => {
                self.domain_key("member_or_instance", &[space_id], &[], PRESENT);
                self.domain_key("non_instance", &[space_id], &[], PRESENT);
            }
            Users {
                personal_space_id: Some(space_id),
                user_id,
                ..
            } => {
                let index = history_index(histories, space_id)?;
                let owner_hash = blake3::hash(user_id.as_bytes());
                identities.observe(index, SpaceIdentity::Personal(owner_hash))?;
                self.domain_key("non_instance", &[space_id], &[], PRESENT);
                self.domain_key("special_space", &[space_id], &[], PRESENT);
                self.domain_key("personal", &[space_id, user_id], &[], PRESENT);
                self.domain_key(
                    "personal_owner",
                    &[space_id],
                    owner_hash.as_bytes(),
                    PRESENT,
                );
            }
            ControlCommands {
                operation_id: Some(id),
                target,
                ..
            } => {
                let kind = if target == "change-space-lifecycle" {
                    "lifecycle"
                } else {
                    "create-space"
                };
                let binding = row
                    .backup_command_binding()?
                    .ok_or_else(|| invalid(ValidationReason::InvalidArchive))?;
                self.operation(id, kind, binding, REQUIRED);
            }
            ControlOperations {
                operation_id,
                kind,
                target_space,
                ..
            } => {
                let (id, kind, space) = (operation_id.clone(), kind.clone(), target_space.clone());
                let links = row.verify_backup_operation(histories)?;
                let identity = self.operation_space(&space, links.kind, &links.owner);
                identities.observe(links.history_index, identity)?;
                if let Some(binding) = links.command {
                    self.operation(&id, &kind, binding, PRESENT);
                }
            }
            _ => {}
        }
        self.full |= self.key_count() > MAX_KEYS_PER_PARTITION;
        Ok(())
    }

    fn operation_space(
        &mut self,
        space: &str,
        kind: SpaceKind,
        owner: &PrincipalId,
    ) -> SpaceIdentity {
        self.domain_key("admission", &[space], &[], REQUIRED);
        match kind {
            SpaceKind::Instance => {
                self.domain_key("instance", &[space], &[], REQUIRED | UNIQUE);
                SpaceIdentity::Instance
            }
            SpaceKind::Personal => {
                self.domain_key("personal", &[space, owner.as_str()], &[], REQUIRED);
                SpaceIdentity::Personal(blake3::hash(owner.as_str().as_bytes()))
            }
            SpaceKind::Shared => {
                self.domain_key("special_space", &[space], &[], FORBIDDEN);
                SpaceIdentity::Shared
            }
        }
    }

    fn operation(&mut self, id: &str, kind: &str, binding: ContentDigest, flag: u8) {
        self.domain_key("operation", &[id, kind], binding.as_bytes(), flag);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_one_retained_instance_creation_per_space() {
        use notarium_core::{
            ids::{HistoryIncarnation, SpaceSeq},
            model::HistoryScope,
        };
        let space = notarium_core::ids::SpaceId::from_bytes([17; 16]);
        let histories = [ChangeCursor {
            scope: HistoryScope {
                space_id: space.clone(),
                incarnation: HistoryIncarnation::from_bytes([1; 16]),
            },
            after: SpaceSeq::ZERO,
        }];
        for split in [false, true] {
            for count in 0..=2 {
                let checked = Relations::default().verify(&Cancellation::default(), |keys| {
                    if split && keys.bits == 0 {
                        keys.full = true;
                        return Ok(());
                    }
                    let mut identities = SpaceIdentities::default();
                    identities.observe(0, SpaceIdentity::Instance)?;
                    keys.control_links(
                        TargetRecord::SpaceAdmission {
                            space_id: space.to_string(),
                            state: "active".into(),
                            revision: 0,
                            admission_epoch: 0,
                        },
                        &histories,
                        &mut identities,
                    )?;
                    keys.control_links(
                        TargetRecord::InstanceSpace {
                            singleton: 1,
                            space_id: space.to_string(),
                        },
                        &histories,
                        &mut identities,
                    )?;
                    for owner in 0..count {
                        keys.operation_space(
                            space.as_str(),
                            SpaceKind::Instance,
                            &PrincipalId::from_bytes([owner; 16]),
                        );
                    }
                    Ok(())
                });
                assert_eq!(checked.is_ok(), count <= 1, "split={split} count={count}");
            }
        }
    }

    #[test]
    fn permanent_control_tables_cross_check_canonical_spaces_without_operations() {
        use notarium_core::{
            ids::{HistoryIncarnation, SpaceSeq},
            model::HistoryScope,
        };
        let instance_space = notarium_core::ids::SpaceId::from_bytes([1; 16]);
        let personal_space = notarium_core::ids::SpaceId::from_bytes([2; 16]);
        let shared_space = notarium_core::ids::SpaceId::from_bytes([3; 16]);
        let orphan_space = notarium_core::ids::SpaceId::from_bytes([4; 16]);
        let owner = PrincipalId::from_bytes([9; 16]);
        let other = PrincipalId::from_bytes([10; 16]);
        let cursor = |space_id: &notarium_core::ids::SpaceId| ChangeCursor {
            scope: HistoryScope {
                space_id: space_id.clone(),
                incarnation: HistoryIncarnation::from_bytes([1; 16]),
            },
            after: SpaceSeq::ZERO,
        };
        let mut histories = vec![
            cursor(&instance_space),
            cursor(&personal_space),
            cursor(&shared_space),
        ];
        histories.sort_by(|a, b| a.scope.space_id.as_str().cmp(b.scope.space_id.as_str()));
        let idx = |space: &notarium_core::ids::SpaceId| {
            histories
                .binary_search_by(|c| c.scope.space_id.as_str().cmp(space.as_str()))
                .unwrap()
        };
        let canonical = || {
            let mut ids = SpaceIdentities::default();
            ids.observe(idx(&instance_space), SpaceIdentity::Instance)
                .unwrap();
            ids.observe(
                idx(&personal_space),
                SpaceIdentity::Personal(blake3::hash(owner.as_str().as_bytes())),
            )
            .unwrap();
            ids.observe(idx(&shared_space), SpaceIdentity::Shared)
                .unwrap();
            ids
        };
        // Valid without any control_operations rows.
        Relations::default()
            .verify(&Cancellation::default(), |keys| {
                let mut ids = canonical();
                for s in [&instance_space, &personal_space, &shared_space] {
                    keys.control_links(
                        TargetRecord::SpaceAdmission {
                            space_id: s.to_string(),
                            state: "active".into(),
                            revision: 0,
                            admission_epoch: 0,
                        },
                        &histories,
                        &mut ids,
                    )?;
                }
                keys.control_links(
                    TargetRecord::InstanceSpace {
                        singleton: 1,
                        space_id: instance_space.to_string(),
                    },
                    &histories,
                    &mut ids,
                )?;
                keys.control_links(
                    TargetRecord::SpaceMembers {
                        space_id: personal_space.to_string(),
                        user_id: owner.to_string(),
                        role: "owner".into(),
                        admission: "active".into(),
                        revision: 0,
                        created_at: 0,
                    },
                    &histories,
                    &mut ids,
                )?;
                keys.control_links(
                    TargetRecord::SpaceMembers {
                        space_id: shared_space.to_string(),
                        user_id: owner.to_string(),
                        role: "owner".into(),
                        admission: "active".into(),
                        revision: 0,
                        created_at: 0,
                    },
                    &histories,
                    &mut ids,
                )?;
                keys.control_links(
                    TargetRecord::Users {
                        user_id: owner.to_string(),
                        username: "owner".into(),
                        email: None,
                        display_name: "Owner".into(),
                        password_hash: None,
                        is_admin: 1,
                        disabled_at: None,
                        personal_space_id: Some(personal_space.to_string()),
                        revision: 0,
                        metadata_revision: 0,
                        auth_version: 0,
                        created_at: 0,
                    },
                    &histories,
                    &mut ids,
                )?;
                Ok(())
            })
            .unwrap();

        // Orphan admission for a space not present in canonical histories fails.
        assert!(
            Relations::default()
                .verify(&Cancellation::default(), |keys| {
                    let mut ids = canonical();
                    keys.control_links(
                        TargetRecord::SpaceAdmission {
                            space_id: orphan_space.to_string(),
                            state: "archived".into(),
                            revision: 0,
                            admission_epoch: 0,
                        },
                        &histories,
                        &mut ids,
                    )
                })
                .is_err()
        );

        // Wrong personal space owner fails without control_operations.
        assert!(
            Relations::default()
                .verify(&Cancellation::default(), |keys| {
                    let mut ids = canonical();
                    keys.control_links(
                        TargetRecord::Users {
                            user_id: other.to_string(),
                            username: "other".into(),
                            email: None,
                            display_name: "Other".into(),
                            password_hash: None,
                            is_admin: 0,
                            disabled_at: None,
                            personal_space_id: Some(personal_space.to_string()),
                            revision: 0,
                            metadata_revision: 0,
                            auth_version: 0,
                            created_at: 0,
                        },
                        &histories,
                        &mut ids,
                    )
                })
                .is_err()
        );

        // InstanceSpace pointing to a Shared Space fails without control_operations.
        assert!(
            Relations::default()
                .verify(&Cancellation::default(), |keys| {
                    let mut ids = canonical();
                    keys.control_links(
                        TargetRecord::InstanceSpace {
                            singleton: 1,
                            space_id: shared_space.to_string(),
                        },
                        &histories,
                        &mut ids,
                    )
                })
                .is_err()
        );
    }

    #[test]
    fn retained_commands_require_their_operation_but_may_expire_first() {
        let binding = ContentDigest::from_bytes([1; 32]);
        let check = |command: bool, operation: Option<(&str, ContentDigest)>| {
            Relations::default()
                .verify(&Cancellation::default(), |keys| {
                    if command {
                        keys.operation("op", "create-space", binding, REQUIRED);
                    }
                    if let Some((kind, digest)) = operation {
                        keys.operation("op", kind, digest, PRESENT);
                    }
                    Ok(())
                })
                .is_ok()
        };
        assert!(check(true, Some(("create-space", binding))));
        assert!(!check(true, None));
        assert!(!check(true, Some(("lifecycle", binding))));
        assert!(!check(
            true,
            Some(("create-space", ContentDigest::from_bytes([2; 32])))
        ));
        assert!(check(false, Some(("create-space", binding))));
    }
}

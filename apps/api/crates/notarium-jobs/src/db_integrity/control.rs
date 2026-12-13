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
}

#[derive(Default)]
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
                self.domain_key("admission", &[space_id], &[], PRESENT);
                if state == "active" {
                    self.domain_key("member_or_instance", &[space_id], &[], REQUIRED);
                    if *revision == 0 && *admission_epoch == 0 {
                        self.domain_key("instance_admission", &[space_id], &[], PRESENT);
                    }
                }
            }
            InstanceSpace { space_id, .. } => {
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
                self.domain_key("non_instance", &[space_id], &[], PRESENT);
                self.domain_key("special_space", &[space_id], &[], PRESENT);
                self.domain_key("personal", &[space_id, user_id], &[], PRESENT);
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
        let space = notarium_core::ids::SpaceId::from_bytes([17; 16]);
        for split in [false, true] {
            for count in 0..=2 {
                let checked = Relations::default().verify(&Cancellation::default(), |keys| {
                    if split && keys.bits == 0 {
                        keys.full = true;
                        return Ok(());
                    }
                    let mut identities = SpaceIdentities::default();
                    keys.control_links(
                        TargetRecord::SpaceAdmission {
                            space_id: space.to_string(),
                            state: "active".into(),
                            revision: 0,
                            admission_epoch: 0,
                        },
                        &[],
                        &mut identities,
                    )?;
                    keys.control_links(
                        TargetRecord::InstanceSpace {
                            singleton: 1,
                            space_id: space.to_string(),
                        },
                        &[],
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

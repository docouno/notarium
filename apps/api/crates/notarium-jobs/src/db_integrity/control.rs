//! SQLite and logical backups share the same Control row types and pass
//! order. Keep only fixed-size witnesses for links outside the SQL schema.
//! The importer can resume transitions, but a backup must capture a settled cut.

use super::*;
use notarium_core::{auth::SpaceKind, ids::ContentDigest, receipt::ChangeCursor};

impl Partition<'_> {
    pub(crate) fn control_links(
        &mut self,
        row: TargetRecord,
        histories: &[ChangeCursor],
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
                self.domain_key("admission", &[&space], &[], REQUIRED);
                match links.kind {
                    SpaceKind::Instance => self.domain_key("instance", &[&space], &[], REQUIRED),
                    SpaceKind::Personal => {
                        self.domain_key("personal", &[&space, links.owner.as_str()], &[], REQUIRED)
                    }
                    SpaceKind::Shared => {
                        self.domain_key("special_space", &[&space], &[], FORBIDDEN)
                    }
                }
                if let Some(binding) = links.command {
                    self.operation(&id, &kind, binding, PRESENT);
                }
            }
            _ => {}
        }
        self.full |= self.key_count() > MAX_KEYS_PER_PARTITION;
        Ok(())
    }

    fn operation(&mut self, id: &str, kind: &str, binding: ContentDigest, flag: u8) {
        self.domain_key("operation", &[id, kind], binding.as_bytes(), flag);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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

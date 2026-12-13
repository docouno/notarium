//! Validate run recovery, pending inputs and shared chat bodies.

use notarium_canonical::chats::verify_chat_body;
use notarium_core::{
    error::{PortError, ValidationReason},
    ids::{AgentRunId, PendingInputId, PrincipalId},
    ports::ChatInputBody,
};
use rusqlite::{Connection, Statement};

use crate::{backup_format::invalid, sqlite_range::sql_error};

// A claim is set and cleared atomically. A previous writer's claim remains
// recoverable, but a future epoch can block takeover even after rotation.
pub(super) fn active_run(
    run: Option<&str>,
    epoch: Option<i64>,
    generation: Option<&str>,
    space_epoch: i64,
) -> Result<(), PortError> {
    match (run, epoch, generation) {
        (None, None, None) => Ok(()),
        (Some(id), Some(epoch), Some(generation))
            if (0..=space_epoch).contains(&epoch) && !generation.is_empty() =>
        {
            AgentRunId::parse(id).map_err(|_| invalid(ValidationReason::InvalidArchive))?;
            Ok(())
        }
        _ => Err(invalid(ValidationReason::InvalidArchive)),
    }
}

pub(super) struct QueuedInput<'a> {
    pub id: &'a str,
    pub ordinal: i64,
    pub author: &'a str,
    pub inline: Option<&'a str>,
    pub base: i64,
    pub run: &'a str,
    pub status: &'a str,
    pub enqueued: i64,
    pub consumed: Option<i64>,
    pub cancelled_by: Option<&'a str>,
}

impl QueuedInput<'_> {
    pub(super) fn check(&self, next_entry: i64) -> Result<(), PortError> {
        let malformed = |_| invalid(ValidationReason::InvalidArchive);
        PendingInputId::parse(self.id).map_err(malformed)?;
        PrincipalId::parse(self.author).map_err(malformed)?;
        AgentRunId::parse(self.run).map_err(malformed)?;
        // Entries are contiguous across forks. Handoff can change both the
        // current branch and the run. Enqueue allocates max(ordinal) + 1.
        if !(0..next_entry).contains(&self.base)
            || !(1..i64::MAX).contains(&self.ordinal)
            || self.enqueued < 1
        {
            return Err(invalid(ValidationReason::InvalidArchive));
        }
        // The body constraint makes an empty inline string exclude a CAS
        // digest. Both terminal transitions clear the body this way.
        match (self.status, self.consumed, self.cancelled_by) {
            ("pending", None, None) => Ok(()),
            ("consumed", Some(seq), None)
                if self.inline == Some("") && self.base < seq && seq < next_entry =>
            {
                Ok(())
            }
            ("cancelled", None, by) if self.inline == Some("") => {
                // A manual dismissal has no run. Finish can replay the IDs
                // cancelled by a successor to the run recorded at enqueue.
                if let Some(run) = by {
                    AgentRunId::parse(run).map_err(malformed)?;
                }
                Ok(())
            }
            _ => Err(invalid(ValidationReason::InvalidArchive)),
        }
    }
}

// A digest can be shared by ordinary text, a structured reply and non-chat
// owners. Verify the strongest requirement against the pinned bytes once.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
pub(crate) enum ChatCheck {
    #[default]
    Skip = 0,
    Text = 1,
    Model = 2,
}

impl ChatCheck {
    pub(super) fn from_format(format: i64) -> Result<Self, PortError> {
        match format {
            0 => Ok(Self::Text),
            1 => Ok(Self::Model),
            _ => Err(invalid(ValidationReason::InvalidArchive)),
        }
    }

    pub(crate) fn check_size(self, raw: u64) -> Result<(), PortError> {
        if self != Self::Skip && raw > ChatInputBody::MAX_ENTRY_BYTES as u64 {
            return Err(invalid(ValidationReason::BudgetExceeded));
        }
        Ok(())
    }

    pub(crate) fn append(self, bytes: &mut Vec<u8>, chunk: &[u8]) -> Result<(), PortError> {
        if self != Self::Skip {
            self.check_size(bytes.len().saturating_add(chunk.len()) as u64)?;
            if bytes.is_empty() {
                bytes.reserve_exact(ChatInputBody::MAX_ENTRY_BYTES);
            }
            bytes.extend_from_slice(chunk);
        }
        Ok(())
    }

    pub(crate) fn verify(self, bytes: &[u8]) -> Result<(), PortError> {
        if self != Self::Skip {
            self.check_size(bytes.len() as u64)?;
            let text = std::str::from_utf8(bytes)
                .map_err(|_| invalid(ValidationReason::InvalidArchive))?;
            if self == Self::Model {
                verify_chat_body(1, "model", Some(text))
                    .map_err(|_| invalid(ValidationReason::InvalidArchive))?;
            }
        }
        Ok(())
    }
}

pub(crate) struct SqliteChatChecks<'a>(Statement<'a>);

impl<'a> SqliteChatChecks<'a> {
    pub(crate) fn new(db: &'a Connection) -> Result<Self, PortError> {
        // Owner identities have been checked in both directions. Pending
        // inputs are always plain. No matching chat owners yields SQL NULL.
        db.prepare(
            "SELECT max(coalesce(e.body_format,0))
             FROM blob_references r INDEXED BY idx_blob_references_digest
             LEFT JOIN chat_entries e ON r.owner_kind='chat_entry' AND e.space_id=r.space_id
               AND e.thread_id=substr(r.owner_id,1,instr(r.owner_id,':')-1)
               AND e.entry_seq=CAST(substr(r.owner_id,instr(r.owner_id,':')+1) AS INTEGER)
             WHERE r.space_id=?1 AND r.content_blake3=?2
               AND r.owner_kind IN ('chat_entry','chat_pending_input')",
        )
        .map(Self)
        .map_err(sql_error)
    }

    pub(crate) fn get(&mut self, space: &str, digest: &[u8]) -> Result<ChatCheck, PortError> {
        let format: Option<i64> = self
            .0
            .query_row((space, digest), |row| row.get(0))
            .map_err(sql_error)?;
        format.map_or(Ok(ChatCheck::Skip), ChatCheck::from_format)
    }
}

// Each completed PostgreSQL partition owns disjoint digests. Two bits per
// retained catalog row cost at most 5,000,000 bytes across all partitions.
#[derive(Default)]
pub(crate) struct SpoolChatChecks(Vec<u8>);

impl SpoolChatChecks {
    pub(super) fn record(
        &mut self,
        count: usize,
        ordinal: usize,
        check: ChatCheck,
    ) -> Result<(), PortError> {
        if self.0.is_empty() {
            if count as u64 > crate::BackupOptions::default().max_index_records {
                return Err(invalid(ValidationReason::BudgetExceeded));
            }
            self.0 = vec![0; count.div_ceil(4)];
        }
        let byte = self
            .0
            .get_mut(ordinal / 4)
            .ok_or_else(|| invalid(ValidationReason::InvalidArchive))?;
        *byte |= (check as u8) << (2 * (ordinal % 4));
        Ok(())
    }

    pub(crate) fn get(&self, ordinal: usize) -> ChatCheck {
        let byte = self.0.get(ordinal / 4).copied().unwrap_or_default();
        match (byte >> (2 * (ordinal % 4))) & 3 {
            0 => ChatCheck::Skip,
            1 => ChatCheck::Text,
            _ => ChatCheck::Model,
        }
    }

    pub(crate) fn bodies(&self) -> impl Iterator<Item = (u64, ChatCheck)> + '_ {
        (0..self.0.len() * 4).filter_map(|ordinal| {
            let check = self.get(ordinal);
            (check != ChatCheck::Skip).then_some((ordinal as u64, check))
        })
    }
}

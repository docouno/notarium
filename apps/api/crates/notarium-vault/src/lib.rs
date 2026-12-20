//! Desktop filesystem materialization and the loopback sidecar boundary.

#[forbid(unsafe_code)]
pub(crate) mod carrier;
pub mod filesystem;
#[forbid(unsafe_code)]
pub(crate) mod materials;
#[forbid(unsafe_code)]
pub mod sidecar;
#[forbid(unsafe_code)]
pub mod sync;

#[forbid(unsafe_code)]
mod journal;
#[forbid(unsafe_code)]
mod paths;
#[forbid(unsafe_code)]
mod publication;
#[forbid(unsafe_code)]
mod watch;

pub use journal::{ConflictReason, DiskConflict};

#[cfg(feature = "test-support")]
#[forbid(unsafe_code)]
pub mod test_support {
    pub mod carrier {
        pub use crate::carrier::{
            conflict_filename, for_import, for_observation, inspect, materialize,
        };
    }

    pub mod materials {
        pub use crate::materials::{FIELDS_SCHEMA_PATH, schema_yaml};
    }
}

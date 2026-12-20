#![forbid(unsafe_code)]

use std::io;

pub(super) fn attach_parent_job() -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "Windows Job lifecycle attachment is unavailable",
    ))
}

use std::{
    fs::Metadata,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};
pub const SOCKET_NAME: &str = "fleetpods.sock";
pub const STATUS_DIR: &str = "fleetpods";
pub const STATUS_FILE: &str = "status.json";
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionPaths {
    pub socket: PathBuf,
    pub status: PathBuf,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PathError {
    RuntimeMissing,
    RuntimeRelative,
    RuntimeUnsafe,
    StateMissing,
}
impl std::fmt::Display for PathError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::RuntimeMissing => "XDG_RUNTIME_DIR is unset; refusing to use /tmp",
            Self::RuntimeRelative => "runtime directory is not absolute",
            Self::RuntimeUnsafe => "runtime directory is unsafe; refusing a shared socket",
            Self::StateMissing => "state directory is not set",
        })
    }
}
pub fn resolve(rt: &Path, meta: &Metadata, state: &Path) -> Result<SessionPaths, PathError> {
    validate_runtime(rt, meta)?;
    ret!(state.as_os_str().is_empty(), Err(PathError::StateMissing));
    Ok(SessionPaths {
        socket: rt.join(SOCKET_NAME),
        status: state.join(STATUS_DIR).join(STATUS_FILE),
    })
}
pub fn validate_runtime(path: &Path, meta: &Metadata) -> Result<(), PathError> {
    ret!(path.as_os_str().is_empty(), Err(PathError::RuntimeMissing));
    ret!(!path.is_absolute(), Err(PathError::RuntimeRelative));
    ret!(
        path == Path::new("/tmp")
            || path.starts_with("/tmp/")
            || !meta.is_dir()
            || meta.uid() != unsafe { libc::geteuid() }
            || meta.mode() & 0o022 != 0,
        Err(PathError::RuntimeUnsafe)
    );
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rejects_tmp_and_a_writable_directory() {
        let tmp = std::fs::metadata("/tmp").unwrap();
        assert_eq!(validate_runtime(Path::new("/tmp"), &tmp), Err(PathError::RuntimeUnsafe));
        assert!(validate_runtime(Path::new("run/user/1000"), &tmp).is_err());
    }
}

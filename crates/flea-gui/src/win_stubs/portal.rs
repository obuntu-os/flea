//! Windows desktop appearance portal shim matching `presentation::portal`.
use super::{diagnostics::Diagnostics, wake::Signal};
use flea::desktop_theme::PortalAppearance;
use std::io;
use std::path::{Path, PathBuf};

pub(super) fn cached(_path: &Path) -> Option<PortalAppearance> {
    None
}

pub(super) struct Worker;

pub(super) struct Initial;

impl Initial {
    pub(super) fn wait(self) -> Option<PortalAppearance> {
        None
    }
}

pub(super) fn start(
    _path: PathBuf,
    _previous: Option<PortalAppearance>,
    _sender: async_channel::Sender<Signal>,
    _diagnostics: Diagnostics,
) -> io::Result<(Worker, Initial)> {
    Ok((Worker, Initial))
}

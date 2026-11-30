//! Names the process that listens on a local port, for diagnostics of a port that is taken.

cfg_select! {
    target_os = "linux" => {
        mod linux;
        use linux as platform;
    }
    target_os = "macos" => {
        mod macos;
        use macos as platform;
    }
    _ => {
        mod unsupported;
        use unsupported as platform;
    }
}

pub(crate) use platform::listening_owner;

pub(crate) struct PortOwner {
    pub(crate) pid: u32,
    pub(crate) command: String,
}

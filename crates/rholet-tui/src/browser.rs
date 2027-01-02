use std::{
    process::{Command, Stdio},
    sync::mpsc::{self, RecvTimeoutError},
    thread,
    time::Duration,
};

/// Starts the default browser on this machine. `false` means that no opener could be started, not
/// that the page failed to load.
pub fn open_browser(url: &str) -> bool {
    let opener = if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    open_browser_with(opener, url)
}

fn open_browser_with(opener: &str, url: &str) -> bool {
    let mut child = match Command::new(opener)
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(child) => child,
        Err(_) => return false,
    };
    let (done, wait) = mpsc::channel();
    thread::spawn(move || {
        let _ = done.send(child.wait());
    });
    match wait.recv_timeout(Duration::from_millis(500)) {
        Ok(Ok(status)) => status.success(),
        Ok(Err(_)) | Err(RecvTimeoutError::Disconnected) => false,
        // Some browsers hand the page to an existing instance only after a short foreground
        // process. A surviving opener is started; a quick nonzero exit is not.
        Err(RecvTimeoutError::Timeout) => true,
    }
}

#[cfg(test)]
mod tests {
    use super::open_browser_with;

    #[test]
    fn an_opener_that_reports_failure_does_not_count_as_opened() {
        assert!(open_browser_with("/bin/true", "https://example.com/"));
        assert!(!open_browser_with("/bin/false", "https://example.com/"));
        assert!(!open_browser_with(
            "/missing/rholet-browser-test",
            "https://example.com/"
        ));
    }
}

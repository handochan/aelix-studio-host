use aionui_runtime::Builder as CmdBuilder;

use crate::error::ShellError;

#[async_trait::async_trait]
pub trait ISystemOpener: Send + Sync {
    fn open_detached(&self, target: &str) -> Result<(), ShellError>;
    async fn run_command(&self, program: &str, args: &[&str]) -> Result<(), ShellError>;
    fn is_tool_available(&self, tool_name: &str) -> bool;
    /// Write `text` to the OS clipboard. Used by the copy-absolute-path endpoint
    /// so the resolved path is placed on the clipboard entirely server-side and
    /// never returned to the client (mirrors the reveal/open capabilities: the
    /// backend performs the OS action itself). Fails on headless/no-clipboard
    /// environments rather than panicking.
    fn copy_to_clipboard(&self, text: &str) -> Result<(), ShellError>;
}

pub struct DefaultSystemOpener;

#[async_trait::async_trait]
impl ISystemOpener for DefaultSystemOpener {
    fn open_detached(&self, target: &str) -> Result<(), ShellError> {
        aionui_runtime::open_target_detached(target).map_err(|e| ShellError::CommandFailed(format!("open: {e}")))?;
        Ok(())
    }

    async fn run_command(&self, program: &str, args: &[&str]) -> Result<(), ShellError> {
        let mut builder = CmdBuilder::clean_cli(program);
        builder
            .args(args)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped());
        let output = builder
            .spawn()
            .map_err(|e| ShellError::CommandFailed(format!("{program}: {e}")))?;

        let result = output
            .wait_with_output()
            .await
            .map_err(|e| ShellError::CommandFailed(format!("{program}: {e}")))?;

        if !result.status.success() {
            // The arguments and the output name the user's files.
            tracing::warn!(
                program,
                exit_code = result.status.code(),
                stderr_bytes = result.stderr.len(),
                "command exited with non-zero status"
            );
        }
        Ok(())
    }

    fn is_tool_available(&self, tool_name: &str) -> bool {
        which::which(tool_name).is_ok()
    }

    fn copy_to_clipboard(&self, text: &str) -> Result<(), ShellError> {
        // arboard is cross-platform (mac/win/linux). Any failure — including a
        // headless/no-display environment (e.g. a remote WebUI server) — maps to a
        // command error rather than a panic. aioncore is long-lived, so on X11 it
        // remains the clipboard owner and the content persists after this returns.
        let mut clipboard =
            arboard::Clipboard::new().map_err(|e| ShellError::CommandFailed(format!("clipboard: {e}")))?;
        clipboard
            .set_text(text.to_owned())
            .map_err(|e| ShellError::CommandFailed(format!("clipboard: {e}")))
    }
}

pub struct NoopSystemOpener;

#[async_trait::async_trait]
impl ISystemOpener for NoopSystemOpener {
    fn open_detached(&self, _target: &str) -> Result<(), ShellError> {
        Ok(())
    }

    async fn run_command(&self, _program: &str, _args: &[&str]) -> Result<(), ShellError> {
        Ok(())
    }

    fn is_tool_available(&self, _tool_name: &str) -> bool {
        true
    }

    fn copy_to_clipboard(&self, _text: &str) -> Result<(), ShellError> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_opener_detects_nonexistent_tool() {
        let opener = DefaultSystemOpener;
        assert!(!opener.is_tool_available("__nonexistent_tool_xyz__"));
    }

    /// Host #90: the arguments and the output of an opener name the user's files.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_failed_command_logs_neither_its_arguments_nor_its_output() {
        use std::sync::{Arc, Mutex};

        const CANARY: &str = "HOST90_OPENER_CANARY";

        #[derive(Clone, Default)]
        struct Log(Arc<Mutex<Vec<u8>>>);
        impl std::io::Write for Log {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let log = Log::default();
        let writer = log.clone();
        let _subscriber = tracing::subscriber::set_default(
            tracing_subscriber::fmt()
                .with_max_level(tracing::Level::TRACE)
                .with_ansi(false)
                .with_writer(move || writer.clone())
                .finish(),
        );
        DefaultSystemOpener
            .run_command("/bin/sh", &["-c", r#"echo "$0" >&2; exit 3"#, CANARY])
            .await
            .unwrap();
        let log = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
        assert!(!log.contains(CANARY), "{log}");
        let expected = format!("program=\"/bin/sh\" exit_code=3 stderr_bytes={}", CANARY.len() + 1);
        assert!(log.contains(&expected), "{log}");
    }

    #[test]
    fn noop_opener_open_detached_succeeds() {
        let opener = NoopSystemOpener;
        assert!(opener.open_detached("https://example.com").is_ok());
    }

    #[tokio::test]
    async fn noop_opener_run_command_succeeds() {
        let opener = NoopSystemOpener;
        assert!(opener.run_command("fake-program", &["arg1"]).await.is_ok());
    }

    #[test]
    fn noop_opener_is_tool_available_always_true() {
        let opener = NoopSystemOpener;
        assert!(opener.is_tool_available("__nonexistent__"));
    }
}

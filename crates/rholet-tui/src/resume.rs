use aws_lc_rs::digest::{SHA256, digest};
use base64::{Engine, engine::general_purpose::STANDARD};
use rholet_protocol::SessionId;
use std::{
    io::{self, Stdout, Write},
    path::Path,
    process,
    time::{SystemTime, UNIX_EPOCH},
};

pub const TOKEN_ENV: &str = "OSC7577_TOKEN";
const MAX_SEQUENCE_BYTES: usize = 2048;
const MAX_ARGV_ELEMENTS: usize = 64;

/// Reports the command that attaches this TUI again after the terminal restarts (OSC 7577).
pub struct ProgramResume<W = Stdout> {
    token: String,
    program: String,
    options: Vec<String>,
    reported: Option<Vec<String>>,
    output: W,
}

impl ProgramResume {
    pub fn new(token: String, program: String, options: Vec<String>) -> Self {
        Self::with_output(token, program, options, io::stdout())
    }
}

impl<W: Write> ProgramResume<W> {
    fn with_output(token: String, program: String, options: Vec<String>, output: W) -> Self {
        Self {
            token,
            program,
            options,
            reported: None,
            output,
        }
    }

    pub fn report(&mut self, session: &SessionId) {
        let argv = self.argv(session);
        if self.reported.as_ref() == Some(&argv) {
            return;
        }
        self.send(argv);
    }

    pub fn report_again(&mut self, session: &SessionId) {
        self.send(self.argv(session));
    }

    fn argv(&self, session: &SessionId) -> Vec<String> {
        let mut argv = vec![self.program.clone(), "attach".into(), session.to_string()];
        argv.extend(self.options.iter().cloned());
        argv
    }

    pub fn clear(&mut self) {
        if self.reported.take().is_some() {
            self.write(&clear_sequence(&self.token));
        }
    }

    fn send(&mut self, argv: Vec<String>) {
        let sequence = command_sequence(&argv, &self.token).unwrap_or_else(|| clear_sequence(&self.token));
        self.reported = Some(argv);
        self.write(&sequence);
    }

    fn write(&mut self, sequence: &str) {
        let _ = self.output.write_all(sequence.as_bytes());
        let _ = self.output.flush();
    }
}

fn command_sequence(argv: &[String], token: &str) -> Option<String> {
    if argv.len() > MAX_ARGV_ELEMENTS || !valid_command(argv) {
        return None;
    }
    let argv = argv
        .iter()
        .map(|arg| STANDARD.encode(arg))
        .collect::<Vec<_>>()
        .join(",");
    let sequence = report_sequence(&[format!("argv={argv}")], token);
    (sequence.len() <= MAX_SEQUENCE_BYTES).then_some(sequence)
}

fn clear_sequence(token: &str) -> String {
    report_sequence(&["clear=1".into()], token)
}

fn report_sequence(pairs: &[String], token: &str) -> String {
    let time = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(1, |time| time.as_secs().max(1));
    report_sequence_at(pairs, token, process::id(), time)
}

fn report_sequence_at(pairs: &[String], token: &str, pid: u32, time: u64) -> String {
    let body = format!("pid={pid}:time={time}:{}", pairs.join(":"));
    let mac = digest(&SHA256, format!("{body}:{token}").as_bytes());
    format!("\x1b]7577;{body}:mac={}\x1b\\", hex(mac.as_ref()))
}

fn hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0xf) as usize] as char);
    }
    out
}

fn reportable(text: &str) -> bool {
    !text.chars().any(char::is_control)
}

fn valid_command(argv: &[String]) -> bool {
    let Some(program) = argv.first() else {
        return false;
    };
    let bare =
        !program.is_empty() && !program.starts_with('-') && !program.chars().any(|c| matches!(c, '/' | '\\'));
    (bare || Path::new(program).is_absolute()) && argv.iter().all(|arg| reportable(arg))
}

#[cfg(test)]
mod tests {
    use super::{ProgramResume, report_sequence_at, valid_command};
    use base64::{Engine, engine::general_purpose::STANDARD};
    use rholet_protocol::SessionId;
    use std::{mem, process};

    const TOKEN: &str = "dummy-token-replace-me";
    const PID: u32 = 74877;
    const TIME: u64 = 1795543200;

    fn sequence(argv: &[&str], pid: u32) -> Option<String> {
        let argv = argv.iter().map(|arg| arg.to_string()).collect::<Vec<_>>();
        if !valid_command(&argv) {
            return None;
        }
        let argv = argv
            .iter()
            .map(|arg| STANDARD.encode(arg))
            .collect::<Vec<_>>()
            .join(",");
        Some(report_sequence_at(&[format!("argv={argv}")], TOKEN, pid, TIME))
    }

    #[test]
    fn remote_options_come_after_the_attach_command() {
        let resume = ProgramResume::new(
            TOKEN.into(),
            "rh".into(),
            vec!["--remote".into(), "ssh://devbox".into()],
        );
        assert_eq!(
            resume.argv(&SessionId::from("01mat3xyz")),
            ["rh", "attach", "01mat3xyz", "--remote", "ssh://devbox"]
        );
    }

    #[test]
    fn command_reports_match_the_protocol_examples() {
        assert_eq!(
            sequence(
                &["nvim", "-S", "/home/user/.local/state/nvim/sessions/8f2c1d.vim"],
                PID
            )
            .unwrap(),
            "\x1b]7577;pid=74877:time=1795543200:argv=bnZpbQ==,LVM=,L2hvbWUvdXNlci8ubG9jYWwvc3RhdGUvbnZpbS9zZXNzaW9ucy84ZjJjMWQudmlt:mac=9dbb99bfb856749a87563839d7ce9062818d78cf25909db93f309e0cd3b1909b\x1b\\"
        );
        assert_eq!(
            sequence(&["resume-wrap", "ssh", "devbox"], 90412).unwrap(),
            "\x1b]7577;pid=90412:time=1795543200:argv=cmVzdW1lLXdyYXA=,c3No,ZGV2Ym94:mac=e76149d0ba54a83570ffab0583867dacdfa23928ba9d18604f0badea88b62b65\x1b\\"
        );
    }

    #[test]
    fn clear_matches_the_protocol_example() {
        assert_eq!(
            report_sequence_at(&["clear=1".into()], TOKEN, PID, TIME),
            "\x1b]7577;pid=74877:time=1795543200:clear=1:mac=c30603369f98fef581a4098be889175b0c74f0641e49f8b25f4326cb38f97c93\x1b\\"
        );
    }

    #[test]
    fn commands_the_protocol_cannot_carry_are_rejected() {
        for argv in [
            vec![],
            vec![""],
            vec!["./rh"],
            vec!["bin/rh"],
            vec!["-rh"],
            vec!["rh", "line\nbreak"],
            vec!["rh", "c1\u{9b}control"],
        ] {
            let argv = argv.iter().map(|arg| arg.to_string()).collect::<Vec<_>>();
            assert!(!valid_command(&argv), "{argv:?}");
        }
        assert!(valid_command(&["/usr/local/bin/rh".into()]));
    }

    fn resume(options: &[&str]) -> ProgramResume<Vec<u8>> {
        let options = options.iter().map(|option| option.to_string()).collect();
        ProgramResume::with_output(TOKEN.into(), "rh".into(), options, Vec::new())
    }

    /// Takes what was written, as the decoded command of each report.
    fn written(resume: &mut ProgramResume<Vec<u8>>) -> Vec<String> {
        let output = String::from_utf8(mem::take(&mut resume.output)).unwrap();
        let own = format!("\x1b]7577;pid={}:time=", process::id());
        output
            .split_terminator("\x1b\\")
            .map(|sequence| {
                let mut pairs = sequence.strip_prefix(&own).unwrap().split(':').skip(1);
                let command = pairs.next().unwrap();
                assert!(pairs.next().unwrap().starts_with("mac="));
                let Some(argv) = command.strip_prefix("argv=") else {
                    return command.to_owned();
                };
                let decode = |arg| STANDARD.decode(arg).unwrap();
                let argv = argv.split(',').map(|arg| String::from_utf8(decode(arg)).unwrap());
                argv.collect::<Vec<_>>().join(" ")
            })
            .collect()
    }

    #[test]
    fn a_command_that_cannot_be_reported_is_withdrawn_once() {
        let mut resume = resume(&["line\nbreak"]);
        for _ in 0..3 {
            resume.report(&"s".into());
        }
        assert_eq!(written(&mut resume), ["clear=1"]);
    }

    #[test]
    fn a_session_is_reported_when_it_changes_or_the_program_continues() {
        let mut resume = resume(&["--remote", "ssh://devbox"]);
        resume.clear();
        assert!(written(&mut resume).is_empty());
        resume.report(&"one".into());
        resume.report(&"one".into());
        assert_eq!(written(&mut resume), ["rh attach one --remote ssh://devbox"]);
        resume.report(&"two".into());
        assert_eq!(written(&mut resume), ["rh attach two --remote ssh://devbox"]);
        resume.report_again(&"two".into());
        assert_eq!(written(&mut resume), ["rh attach two --remote ssh://devbox"]);
        resume.clear();
        resume.clear();
        assert_eq!(written(&mut resume), ["clear=1"]);
    }

    #[test]
    fn a_command_beyond_the_protocol_limits_is_withdrawn() {
        let long = "a".repeat(1300);
        let too_long = "a".repeat(1500);
        let reported = |options: &[&str]| {
            let mut resume = resume(options);
            resume.report(&"s".into());
            written(&mut resume)
        };
        assert_eq!(reported(&["x"; 61]), [format!("rh attach s{}", " x".repeat(61))]);
        assert_eq!(reported(&["x"; 62]), ["clear=1"]);
        assert_eq!(reported(&[&long]), [format!("rh attach s {long}")]);
        assert_eq!(reported(&[&too_long]), ["clear=1"]);
    }
}

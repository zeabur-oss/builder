//! Turns Kiri Forge's plain progress log into the statuses `buildctl --progress rawjson` prints,
//! which [`crate::progress`] and `StepLog` read. Forge has no machine-readable progress.
//!
//! Its lines (`src/build/progress.rs`, v0.1.6): `#1 <name>` starts a step, then `#1 CACHED`,
//! `#1 DONE 1.2s`, `#1 ERROR: <message>`, `#1 0.123 <output>` and `#1 <status> done`.
//! The times here are when a line is read.

use std::collections::BTreeSet;

use base64::Engine as _;
use jiff::Timestamp;
use zeabur_builder_core::progress::{Log, SolveStatus, Vertex};

/// The steps seen so far.
#[derive(Debug, Default)]
pub(crate) struct PlainLog {
    started: BTreeSet<String>,
}

impl PlainLog {
    /// `line` as `buildctl` would print it: a status, or its `error:` line.
    pub(crate) fn line(&mut self, line: &str, now: Timestamp) -> String {
        if let Some(error) = line.strip_prefix("ERROR: ") {
            return format!("error: {error}");
        }
        let Some((number, text)) = line
            .strip_prefix('#')
            .and_then(|rest| rest.split_once(' '))
            .filter(|(number, _)| number.parse::<u32>().is_ok())
        else {
            return line.to_owned();
        };
        let mut vertex = Vertex {
            digest: number.to_owned(),
            ..Vertex::default()
        };
        let mut status = SolveStatus::default();
        if self.started.insert(number.to_owned()) {
            text.clone_into(&mut vertex.name);
            vertex.started = Some(now.to_string());
        } else if text == "CACHED" {
            vertex.cached = true;
            vertex.completed = Some(now.to_string());
        } else if text.starts_with("DONE ") {
            vertex.completed = Some(now.to_string());
        } else if let Some(error) = text.strip_prefix("ERROR: ") {
            vertex.error = Some(error.to_owned());
            vertex.completed = Some(now.to_string());
        } else {
            let output = text
                .split_once(' ')
                .filter(|(seconds, _)| seconds.parse::<f64>().is_ok())
                .map_or(text, |(_, output)| output);
            status.logs.push(Log {
                vertex: vertex.digest,
                stream: 1,
                data: base64::engine::general_purpose::STANDARD.encode(format!("{output}\n")),
            });
            return serde_json::to_string(&status).unwrap_or_default();
        }
        status.vertexes.push(vertex);
        serde_json::to_string(&status).unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use zeabur_builder_core::progress::StepLog;
    use zeabur_builder_core::result::StepState;

    use super::*;
    use crate::progress::Renderer;

    #[test]
    fn a_plain_log_gives_the_steps_and_the_error() {
        let log = "#1 [1/3] FROM alpine\n#1 CACHED\n\n#2 [2/3] RUN make\n#2 0.120 cc -o app\n\
                   #2 DONE 1.5s\n\n#3 [3/3] RUN false\n#3 ERROR: exit code: 1\n\n\
                   ERROR: failed to build: exit code: 1";
        let mut plain = PlainLog::default();
        let mut steps = StepLog::default();
        let mut renderer = Renderer::default();
        let mut events = Vec::new();
        for line in log.lines() {
            let line = plain.line(line, Timestamp::UNIX_EPOCH);
            steps.line(&line);
            events.extend(renderer.line(&line));
        }
        assert!(events.iter().any(|event| event.contains("\"cc -o app\"")));
        assert_eq!(
            renderer.last_error.as_deref(),
            Some("failed to build: exit code: 1")
        );
        let (steps, failed) = steps.finish();
        let states: Vec<_> = steps
            .iter()
            .map(|step| (step.name.as_str(), step.cached, step.state))
            .collect();
        assert_eq!(
            states,
            [
                ("[1/3] FROM alpine", true, StepState::Succeeded),
                ("[2/3] RUN make", false, StepState::Succeeded),
                ("[3/3] RUN false", false, StepState::Failed),
            ]
        );
        assert_eq!(failed.unwrap().message, "exit code: 1");
    }
}

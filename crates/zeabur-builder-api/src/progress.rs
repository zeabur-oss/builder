//! Each line of the build container's log is one JSON event.
//! Vertex numbers start at one and stay unique across runs within a build.

use serde::{Deserialize, Serialize};

/// A step update, a line of step output, or a message from buildctl.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "lowercase")]
/// Readers default to owned strings. Writers can borrow with `ProgressEvent<&str>`.
#[non_exhaustive]
pub enum ProgressEvent<S = String> {
    /// The step began at an RFC 3339 timestamp.
    Started {
        /// Step number within this build.
        vertex: usize,
        /// Step name.
        name: S,
        /// Start time.
        time: S,
    },
    /// The builder reused a cached result.
    Cached {
        /// Step number within this build.
        vertex: usize,
        /// Step name.
        name: S,
    },
    /// The step finished. Duration is absent when timestamps are unavailable.
    Done {
        /// Step number within this build.
        vertex: usize,
        /// Step name.
        name: S,
        /// Elapsed seconds, when known.
        #[serde(skip_serializing_if = "Option::is_none")]
        seconds: Option<f64>,
    },
    /// The step failed.
    Error {
        /// Step number within this build.
        vertex: usize,
        /// Step name.
        name: S,
        /// Elapsed seconds, when known.
        #[serde(skip_serializing_if = "Option::is_none")]
        seconds: Option<f64>,
        /// Failure reported by the builder.
        message: S,
    },
    /// One line from stdout or stderr.
    Log {
        /// Step number within this build.
        vertex: usize,
        /// Step name.
        name: S,
        /// Output stream.
        stream: S,
        /// Line without its trailing newline.
        text: S,
    },
    /// A buildctl message outside a step.
    Message {
        /// Line without its trailing newline.
        text: S,
    },
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::ProgressEvent;

    #[test]
    fn round_trips_pod_log_lines() {
        for line in [
            json!({"event":"started","vertex":1,"name":"build","time":"2026-01-01T00:00:00Z"}),
            json!({"event":"cached","vertex":1,"name":"build"}),
            json!({"event":"done","vertex":1,"name":"build","seconds":0.25}),
            json!({"event":"error","vertex":1,"name":"build","message":"failed"}),
            json!({"event":"log","vertex":1,"name":"build","stream":"stderr","text":"a\nb"}),
            json!({"event":"message","text":"retrying"}),
        ] {
            let event: ProgressEvent = serde_json::from_value(line.clone()).unwrap();
            assert_eq!(serde_json::to_value(event).unwrap(), line);
        }
    }
}

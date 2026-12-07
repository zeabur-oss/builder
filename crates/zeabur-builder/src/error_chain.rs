//! Error text that keeps the causes a wrapper's `Display` leaves out.

use std::error::Error;

/// `error` and each of its sources, outermost first, joined with `: `.
pub(crate) fn error_chain(error: &(dyn Error + 'static)) -> String {
    let mut text = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        text.push_str(": ");
        text.push_str(&cause.to_string());
        source = cause.source();
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, thiserror::Error)]
    #[error("outer")]
    struct Outer(#[source] Middle);

    #[derive(Debug, thiserror::Error)]
    #[error("middle")]
    struct Middle(#[source] std::io::Error);

    #[test]
    fn the_chain_runs_from_the_outermost_error_to_the_root_cause() {
        let error = Outer(Middle(std::io::Error::other("lookup failed")));
        assert_eq!(error_chain(&error), "outer: middle: lookup failed");
    }

    #[test]
    fn an_error_without_a_source_is_its_own_text() {
        assert_eq!(error_chain(&std::io::Error::other("alone")), "alone");
    }
}

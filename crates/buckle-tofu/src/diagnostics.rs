//! OpenTofu's diagnostics, from any command run with `-json`.

use buckle_core::secrets::redact::Redactor;
use serde::Deserialize;

/// One line of machine-readable output.
#[derive(Debug, Deserialize)]
pub(crate) struct Line {
    #[serde(rename = "type", default)]
    pub kind: String,
    #[serde(default)]
    pub diagnostic: Option<Diagnostic>,
    #[serde(default)]
    pub hook: Option<Hook>,
}

impl Line {
    pub fn parse(line: &str) -> Option<Line> {
        serde_json::from_str(line).ok()
    }
}

/// What happened to one resource during an apply.
#[derive(Debug, Default, Deserialize)]
pub(crate) struct Hook {
    #[serde(default)]
    pub resource: HookResource,
    #[serde(default)]
    pub action: String,
    #[serde(default)]
    pub elapsed_seconds: f64,
    /// What a provisioner printed.
    #[serde(default)]
    pub output: String,
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct HookResource {
    #[serde(default)]
    pub addr: String,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct Diagnostic {
    #[serde(default)]
    pub severity: String,
    #[serde(default)]
    pub summary: String,
    #[serde(default)]
    pub detail: String,
    /// The resource it is about.
    #[serde(default)]
    pub address: Option<String>,
    #[serde(default)]
    pub range: Option<Range>,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct Range {
    #[serde(default)]
    pub filename: String,
    pub start: Position,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct Position {
    pub line: u64,
}

impl Diagnostic {
    pub fn is_error(&self) -> bool {
        self.severity == "error"
    }

    /// The summary, and what it is about.
    fn headline(&self) -> String {
        let at = match (&self.address, &self.range) {
            (Some(address), _) => format!("{address}: "),
            (None, Some(range)) if !range.filename.is_empty() => {
                format!("{} line {}: ", range.filename, range.start.line)
            }
            _ => String::new(),
        };
        format!("{at}{}", self.summary)
    }

    /// The diagnostic on one line, for a plan's warnings.
    pub fn line(&self, redactor: &Redactor) -> String {
        let detail = self.detail.split_whitespace().collect::<Vec<_>>().join(" ");
        let text = if detail.is_empty() {
            self.headline()
        } else {
            format!("{}. {detail}", self.headline().trim_end_matches('.'))
        };
        redactor.redact(&text).into_inner()
    }

    pub fn error(&self, redactor: &Redactor) -> buckle_core::Error {
        let clean = |text: &str| redactor.redact(text).into_inner();
        let advice = &[
            "Fix the stack's .tf files or its stack.yaml, or retry if the provider's API was at fault.",
        ];
        if self.detail.is_empty() {
            buckle_core::error::user(clean(&self.headline()), advice)
        } else {
            buckle_core::error::wrap_user(clean(&self.detail), clean(&self.headline()), advice)
        }
    }
}

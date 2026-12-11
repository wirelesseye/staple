use std::fmt;

use crate::Span;

/// How serious a [`Diagnostic`] is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Severity {
    Error,
    Warning,
    /// Not a problem with the program, though it may be why it can't be
    /// compiled yet.
    Information,
}

/// Names a warning, for `@allow` and for editors.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DiagnosticCode {
    /// A name that nothing refers to.
    UnusedVariables,
    /// An `@allow` of a code that doesn't exist.
    UnknownCode,
}

impl DiagnosticCode {
    const ALL: [Self; 2] = [Self::UnusedVariables, Self::UnknownCode];

    pub fn name(self) -> &'static str {
        match self {
            Self::UnusedVariables => "unused_variables",
            Self::UnknownCode => "unknown_code",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|code| code.name() == name)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Diagnostic {
    pub severity: Severity,
    /// Set on warnings.
    pub code: Option<DiagnosticCode>,
    pub span: Span,
    pub message: String,
}

impl Diagnostic {
    /// An error.
    pub fn new(span: Span, message: impl Into<String>) -> Self {
        Self {
            severity: Severity::Error,
            code: None,
            span,
            message: message.into(),
        }
    }

    pub fn warning(code: DiagnosticCode, span: Span, message: impl Into<String>) -> Self {
        Self {
            severity: Severity::Warning,
            code: Some(code),
            ..Self::new(span, message)
        }
    }

    pub fn information(span: Span, message: impl Into<String>) -> Self {
        Self {
            severity: Severity::Information,
            ..Self::new(span, message)
        }
    }
}

impl fmt::Display for Diagnostic {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.span {
            Span::User {
                source,
                range,
                location,
            } => {
                let source = source.as_deref().map(|source| format!("{source}: "));
                if let Some(location) = location {
                    write!(
                        formatter,
                        "{}{} at line {}, column {}",
                        source.as_deref().unwrap_or_default(),
                        self.message,
                        location.line,
                        location.column
                    )
                } else {
                    write!(
                        formatter,
                        "{}{} at byte {}",
                        source.as_deref().unwrap_or_default(),
                        self.message,
                        range.start
                    )
                }
            }
            Span::Compiler => formatter.write_str(&self.message),
        }
    }
}

impl std::error::Error for Diagnostic {}

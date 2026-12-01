use core::{
    error::Error,
    fmt::{self, Display, Formatter},
};
use winnow::error::ContextError;

/// A parse error.
#[derive(Debug, PartialEq, Eq)]
pub struct ParseError {
    message: String,
}

impl Display for ParseError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}", self.message)
    }
}

impl Error for ParseError {}

impl<'a> From<winnow::error::ParseError<&'a str, ContextError>> for ParseError {
    fn from(error: winnow::error::ParseError<&'a str, ContextError>) -> Self {
        Self {
            message: error.to_string(),
        }
    }
}

//! A parser for Relax NG Compact Syntax.

mod error;
mod parser;

pub use self::error::ParseError;
use self::parser::schema;
use crate::ast::Schema;
use winnow::Parser;

/// Parses a schema.
pub fn parse_schema(input: &str) -> Result<Schema, ParseError> {
    Ok(schema.parse(input)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use indoc::indoc;
    use insta::{assert_debug_snapshot, assert_snapshot};
    use rstest::rstest;
    use std::{
        fs::read_to_string,
        path::{Path, PathBuf},
    };

    #[rstest]
    fn parse_file(#[files("../vendor/validator/**/schema/**/*.rnc")] path: PathBuf) {
        assert_debug_snapshot!(
            path.strip_prefix(Path::new("../vendor/validator").canonicalize().unwrap())
                .unwrap()
                .display()
                .to_string(),
            parse_schema(&read_to_string(&path).unwrap()).unwrap()
        );
    }

    #[test]
    fn fail_on_include_nested_in_include_block() {
        assert!(parse_schema("include \"foo.rnc\" { include \"bar.rnc\" }").is_err());
    }

    #[test]
    fn fail_on_invalid_pattern() {
        assert_snapshot!(
            parse_schema(indoc! {"
                start = foo
                foo = element foo { empty }
                bar = ]
            "})
            .unwrap_err()
            .to_string()
        );
    }
}

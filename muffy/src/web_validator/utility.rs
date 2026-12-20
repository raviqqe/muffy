use super::HREF_ATTRIBUTES;
use crate::{element::Element, error::ItemError};
use core::iter;
use itertools::Itertools;
use muffy_document::document;
use muffy_validation::MarkupError;
use std::{
    collections::HashMap,
    path::{Component, Path, PathBuf},
};
use url::Url;

// We normalize paths as a file can have many URLs. Also, percent-encoded
// slashes can leave parent directories in converted paths.
pub fn convert_file_url(url: &Url) -> Result<PathBuf, ItemError> {
    url.to_file_path()
        .ok()
        .filter(|path| {
            !path
                .components()
                .any(|component| component == Component::ParentDir)
        })
        .map(|path| path.components().collect())
        .ok_or_else(|| ItemError::FileNotFound(url.path().into()))
}

pub fn convert_file_path(path: &Path) -> Result<Url, ItemError> {
    Url::from_file_path(path).map_err(|()| ItemError::FileNotFound(path.into()))
}

pub fn collect_links(attributes: &HashMap<&str, &str>) -> Vec<(&'static str, Vec<String>)> {
    HREF_ATTRIBUTES
        .iter()
        .chain(&["src"])
        .filter_map(|name| Some((*name, vec![attributes.get(name)?.to_string()])))
        .chain(
            attributes
                .get("srcset")
                .map(|value| ("srcset", parse_srcset(value).map(Into::into).collect())),
        )
        .collect()
}

pub fn parse_srcset(srcset: &str) -> impl Iterator<Item = &str> + '_ {
    let mut rest = srcset;

    iter::from_fn(move || {
        rest = rest.trim_start_matches(|char: char| char.is_whitespace() || char == ',');

        let url =
            rest[..rest.find(char::is_whitespace).unwrap_or(rest.len())].trim_end_matches(',');

        rest = &rest[rest[url.len()..]
            .find(',')
            .map_or(rest.len(), |index| url.len() + index)..];

        (!url.is_empty()).then_some(url)
    })
}

pub fn create_output_element<'a>(
    element: &document::Element,
    attributes: &HashMap<&str, &str>,
    link_attributes: impl IntoIterator<Item = &'a str>,
    validation_result: &'a Result<(), MarkupError>,
) -> Element {
    Element::new(
        element.name().into(),
        link_attributes
            .into_iter()
            .chain(
                if let Err(MarkupError::InvalidElement {
                    invalid_attributes, ..
                }) = validation_result
                {
                    invalid_attributes
                        .keys()
                        .map(AsRef::as_ref)
                        .collect::<Vec<_>>()
                } else {
                    Default::default()
                },
            )
            .unique()
            .filter_map(|name| {
                attributes
                    .get(name)
                    .map(|value| (name.to_string(), value.to_string()))
            })
            .sorted()
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;

    #[test]
    fn parse_url() {
        assert_eq!(parse_srcset("/foo.png").collect::<Vec<_>>(), ["/foo.png"]);
    }

    #[test]
    fn parse_url_with_descriptor() {
        assert_eq!(
            parse_srcset("/foo.png 2x").collect::<Vec<_>>(),
            ["/foo.png"]
        );
    }

    #[test]
    fn parse_multiple_urls() {
        assert_eq!(
            parse_srcset("/foo.png, /bar.png 2x, /baz.png 800w").collect::<Vec<_>>(),
            ["/foo.png", "/bar.png", "/baz.png"]
        );
    }

    #[test]
    fn skip_empty_entry() {
        assert_eq!(
            parse_srcset("/foo.png,, /bar.png").collect::<Vec<_>>(),
            ["/foo.png", "/bar.png"]
        );
    }

    #[test]
    fn skip_trailing_comma() {
        assert_eq!(parse_srcset("/foo.png,").collect::<Vec<_>>(), ["/foo.png"]);
    }

    #[test]
    fn parse_data_url() {
        assert_eq!(
            parse_srcset("data:image/png;base64,abc 2x, /bar.png").collect::<Vec<_>>(),
            ["data:image/png;base64,abc", "/bar.png"]
        );
    }

    #[test]
    fn parse_urls_with_width_descriptors() {
        assert_eq!(
            parse_srcset("small.jpg 500w, medium.jpg 1000w, large.jpg 1500w").collect::<Vec<_>>(),
            ["small.jpg", "medium.jpg", "large.jpg"]
        );
    }
}

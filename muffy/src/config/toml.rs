use super::{ConfigError, SerializableConfig};
use std::path::Path;
use tokio::fs::{canonicalize, read_to_string};

/// Reads a configuration file recursively.
pub async fn read_config(path: &Path) -> Result<SerializableConfig, ConfigError> {
    let mut paths = vec![];
    let mut previous_path = canonicalize(path).await?;
    let mut config = read_bare_config(&previous_path).await?;

    while let Some(path) = config.extend() {
        let path = canonicalize(
            previous_path
                .parent()
                .unwrap_or_else(|| Path::new("."))
                .join(path),
        )
        .await?;

        if let Some(index) = paths.iter().position(|item| item == &path) {
            paths.push(path);
            return Err(ConfigError::CircularConfigFiles(paths[index..].to_vec()));
        }

        paths.push(path.clone());
        let mut parent = read_bare_config(&path).await?;
        parent.merge(config);
        config = parent;
        previous_path = path;
    }

    Ok(config)
}

async fn read_bare_config(path: &Path) -> Result<SerializableConfig, ConfigError> {
    toml::from_str::<SerializableConfig>(&read_to_string(&path).await?)?
        .resolve_roots(path.parent().unwrap_or_else(|| Path::new(".")))
        .await
}

#[cfg(test)]
mod tests {
    use super::{ConfigError, read_config};
    use crate::config::compile_config;
    use indoc::indoc;
    use itertools::Itertools;
    use pretty_assertions::assert_eq;
    use tempfile::tempdir;
    #[cfg(unix)]
    use tokio::fs::symlink;
    use tokio::fs::{canonicalize, create_dir_all, write};
    use url::Url;

    #[tokio::test]
    async fn merge_configs() {
        let directory = tempdir().unwrap();
        let directory = directory.path();
        let base_file = directory.join("base.toml");
        let middle_file = directory.join("middle.toml");
        let child_file = directory.join("child.toml");

        write(
            &base_file,
            indoc! {r#"
                concurrency = 1
                [sites.default]
                roots = ["https://example.com/"]
                max_redirects = 5
            "#},
        )
        .await
        .unwrap();
        write(
            &middle_file,
            indoc! {r#"
                extend = "base.toml"
                concurrency = 2
                [sites.default]
                max_redirects = 10
            "#},
        )
        .await
        .unwrap();
        write(
            &child_file,
            indoc! {r#"
                extend = "middle.toml"
                [sites.default]
                recurse = true
            "#},
        )
        .await
        .unwrap();

        let config = compile_config(read_config(&child_file).await.unwrap()).unwrap();

        assert_eq!(config.concurrency().global(), Some(2));

        let site = config.sites().get("example.com").unwrap();

        assert_eq!(site[0].1.max_redirects(), 10);
        assert!(site[0].1.recursive());
        assert_eq!(
            config.roots().map(Url::as_str).collect::<Vec<_>>(),
            vec!["https://example.com/"]
        );
    }

    #[tokio::test]
    async fn resolve_relative_files() {
        let directory = tempdir().unwrap();
        let directory = directory.path();
        let base_file = directory.join("base.toml");
        let sub_directory = directory.join("nested");
        let child_file = sub_directory.join("child.toml");

        create_dir_all(&sub_directory).await.unwrap();
        write(
            &base_file,
            indoc! {r#"
                concurrency = 5
                sites = {}
            "#},
        )
        .await
        .unwrap();
        write(
            &child_file,
            indoc! {r#"
                extend = "../base.toml"
                sites = {}
            "#},
        )
        .await
        .unwrap();

        let config = compile_config(read_config(&child_file).await.unwrap()).unwrap();

        assert_eq!(config.concurrency().global(), Some(5));
    }

    #[tokio::test]
    async fn resolve_relative_roots() {
        let directory = tempdir().unwrap();
        let directory = canonicalize(directory.path()).await.unwrap();
        let file = directory.join("muffy.toml");

        write(
            &file,
            indoc! {r#"
                [sites.default]
                recurse = true
                roots = ["README.md", "https://example.com/"]
            "#},
        )
        .await
        .unwrap();

        assert_eq!(
            compile_config(read_config(&file).await.unwrap())
                .unwrap()
                .roots()
                .map(Url::as_str)
                .sorted()
                .collect::<Vec<_>>(),
            vec![
                Url::from_file_path(directory.join("README.md"))
                    .unwrap()
                    .as_str(),
                "https://example.com/"
            ]
        );
    }

    #[tokio::test]
    async fn resolve_relative_roots_in_extended_file() {
        let directory = tempdir().unwrap();
        let directory = canonicalize(directory.path()).await.unwrap();
        let base_file = directory.join("base.toml");
        let sub_directory = directory.join("nested");
        let child_file = sub_directory.join("child.toml");

        create_dir_all(&sub_directory).await.unwrap();
        write(
            &base_file,
            indoc! {r#"
                [sites.foo]
                recurse = true
                roots = ["foo.md"]
            "#},
        )
        .await
        .unwrap();
        write(
            &child_file,
            indoc! {r#"
                extend = "../base.toml"

                [sites.bar]
                recurse = true
                roots = ["bar.md", "../baz.md"]
            "#},
        )
        .await
        .unwrap();

        assert_eq!(
            compile_config(read_config(&child_file).await.unwrap())
                .unwrap()
                .roots()
                .map(Url::as_str)
                .sorted()
                .collect::<Vec<_>>(),
            vec![
                Url::from_file_path(directory.join("baz.md"))
                    .unwrap()
                    .as_str(),
                Url::from_file_path(directory.join("foo.md"))
                    .unwrap()
                    .as_str(),
                Url::from_file_path(sub_directory.join("bar.md"))
                    .unwrap()
                    .as_str(),
            ]
        );
    }

    #[tokio::test]
    async fn resolve_relative_roots_for_relative_file() {
        let directory = tempdir().unwrap();
        let file = directory.path().join("foo").join("..").join("muffy.toml");

        create_dir_all(directory.path().join("foo")).await.unwrap();
        write(
            &file,
            indoc! {r#"
                [sites.default]
                recurse = true
                roots = ["README.md"]
            "#},
        )
        .await
        .unwrap();

        assert_eq!(
            compile_config(read_config(&file).await.unwrap())
                .unwrap()
                .roots()
                .map(Url::as_str)
                .collect::<Vec<_>>(),
            vec![
                Url::from_file_path(
                    canonicalize(directory.path())
                        .await
                        .unwrap()
                        .join("README.md")
                )
                .unwrap()
                .as_str()
            ]
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn resolve_root_with_symbolic_link() {
        let directory = tempdir().unwrap();
        let directory = canonicalize(directory.path()).await.unwrap();
        let file = directory.join("muffy.toml");

        create_dir_all(directory.join("foo")).await.unwrap();
        write(directory.join("foo/README.md"), "").await.unwrap();
        symlink("foo", directory.join("bar")).await.unwrap();
        write(
            &file,
            indoc! {r#"
                [sites.default]
                recurse = true
                roots = ["bar/README.md"]
                ignored_fragments = ["baz"]
            "#},
        )
        .await
        .unwrap();

        let config = compile_config(read_config(&file).await.unwrap()).unwrap();
        let url = Url::from_file_path(directory.join("foo/README.md")).unwrap();

        assert_eq!(
            config.roots().map(Url::as_str).collect::<Vec<_>>(),
            vec![url.as_str()]
        );
        assert_eq!(config.site(&url).ignored_fragments().len(), 1);
    }

    #[tokio::test]
    async fn resolve_root_with_trailing_slash() {
        let directory = tempdir().unwrap();
        let directory = canonicalize(directory.path()).await.unwrap();
        let file = directory.join("muffy.toml");

        create_dir_all(directory.join("foo")).await.unwrap();
        write(
            &file,
            indoc! {r#"
                [sites.foo]
                roots = ["foo/"]
            "#},
        )
        .await
        .unwrap();

        let config = compile_config(read_config(&file).await.unwrap()).unwrap();

        assert_eq!(
            config
                .site(&Url::from_file_path(directory.join("foo/bar.md")).unwrap())
                .id(),
            Some(&"foo".into())
        );
        assert_eq!(
            config
                .site(&Url::from_file_path(directory.join("foo.md")).unwrap())
                .id(),
            None
        );
        assert_eq!(
            config
                .site(&Url::from_file_path(directory.join("foo-bar/baz.md")).unwrap())
                .id(),
            None
        );
    }

    #[tokio::test]
    async fn resolve_ignored_root_with_trailing_slash() {
        let directory = tempdir().unwrap();
        let directory = canonicalize(directory.path()).await.unwrap();
        let file = directory.join("muffy.toml");

        create_dir_all(directory.join("foo")).await.unwrap();
        write(
            &file,
            indoc! {r#"
                [sites.foo]
                roots = ["foo/"]
                ignore = true
            "#},
        )
        .await
        .unwrap();

        let config = compile_config(read_config(&file).await.unwrap()).unwrap();

        assert!(config.ignored_links().any(|pattern| {
            pattern.is_match(
                Url::from_file_path(directory.join("foo/bar.md"))
                    .unwrap()
                    .as_str(),
            )
        }));
        assert!(!config.ignored_links().any(|pattern| {
            pattern.is_match(
                Url::from_file_path(directory.join("foo.md"))
                    .unwrap()
                    .as_str(),
            )
        }));
        assert!(!config.ignored_links().any(|pattern| {
            pattern.is_match(
                Url::from_file_path(directory.join("foo-bar/baz.md"))
                    .unwrap()
                    .as_str(),
            )
        }));
    }

    #[tokio::test]
    async fn detect_circular_extends() {
        let directory = tempdir().unwrap();
        let directory = directory.path();
        let first_file = directory.join("first.toml");
        let second_file = directory.join("second.toml");

        write(
            &first_file,
            indoc! {r#"
                extend = "second.toml"
                sites = {}
            "#},
        )
        .await
        .unwrap();
        write(
            &second_file,
            indoc! {r#"
                extend = "first.toml"
                sites = {}
            "#},
        )
        .await
        .unwrap();

        let result = read_config(&first_file).await;

        assert!(matches!(result, Err(ConfigError::CircularConfigFiles(_))));
    }
}

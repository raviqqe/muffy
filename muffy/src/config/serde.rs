use super::{error::ConfigError, parse_root};
use crate::config::{
    DEFAULT_ACCEPTED_SCHEMES, DEFAULT_ACCEPTED_STATUS_CODES, DEFAULT_MAX_REDIRECTS, DEFAULT_TIMEOUT,
};
use alloc::{collections::BTreeMap, sync::Arc};
use duration_string::DurationString;
use futures::future::try_join_all;
use http::{HeaderName, HeaderValue, StatusCode};
use itertools::Itertools;
use petgraph::{
    Graph,
    algo::{kosaraju_scc, toposort},
    graph::{DefaultIx, NodeIndex},
};
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::LazyLock,
};
use url::Url;

static DEFAULT_SITE_CONFIG: LazyLock<super::SiteConfig> = LazyLock::new(|| {
    super::SiteConfig::default()
        .set_status(super::StatusConfig::new(
            DEFAULT_ACCEPTED_STATUS_CODES.iter().copied().collect(),
        ))
        .set_scheme(super::SchemeConfig::new(
            DEFAULT_ACCEPTED_SCHEMES
                .iter()
                .copied()
                .map(ToOwned::to_owned)
                .collect(),
        ))
        .set_max_redirects(DEFAULT_MAX_REDIRECTS)
        .set_timeout(DEFAULT_TIMEOUT.into())
});

/// A serializable configuration.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SerializableConfig {
    extend: Option<PathBuf>,
    concurrency: Option<usize>,
    cache: Option<GlobalCacheConfig>,
    rate_limit: Option<RateLimitConfig>,
    sites: BTreeMap<String, SiteConfig>,
}

impl SerializableConfig {
    /// Returns a configuration file path to extend from.
    pub fn extend(&self) -> Option<&Path> {
        self.extend.as_deref()
    }

    /// Resolves roots as URLs or file paths relative to a directory.
    pub async fn resolve_roots(self, directory: &Path) -> Result<Self, ConfigError> {
        Ok(Self {
            sites: try_join_all(self.sites.into_iter().map(|(name, site)| async move {
                Ok::<_, ConfigError>((name, site.resolve_roots(directory).await?))
            }))
            .await?
            .into_iter()
            .collect(),
            ..self
        })
    }

    /// Merges another configuration.
    pub fn merge(&mut self, other: Self) {
        if other.concurrency.is_some() {
            self.concurrency = other.concurrency;
        }

        if let Some(other) = other.cache {
            if let Some(cache) = &mut self.cache {
                cache.merge(other);
            } else {
                self.cache = Some(other);
            }
        }

        if let Some(limit) = other.rate_limit {
            self.rate_limit = Some(limit);
        }

        for (name, other) in other.sites {
            if let Some(site) = self.sites.get_mut(&name) {
                site.merge(other);
            } else {
                self.sites.insert(name, other);
            }
        }
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct GlobalCacheConfig {
    persistent: Option<bool>,
}

impl GlobalCacheConfig {
    const fn merge(&mut self, other: Self) {
        if other.persistent.is_some() {
            self.persistent = other.persistent;
        }
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SiteConfig {
    cache: Option<CacheConfig>,
    concurrency: Option<usize>,
    extend: Option<String>,
    headers: Option<HashMap<String, String>>,
    ignore: Option<bool>,
    ignored_fragments: Option<Vec<String>>,
    max_redirects: Option<usize>,
    rate_limit: Option<RateLimitConfig>,
    recurse: Option<bool>,
    retry: Option<RetryConfig>,
    roots: Option<HashSet<String>>,
    schemes: Option<HashSet<String>>,
    statuses: Option<HashSet<u16>>,
    timeout: Option<DurationString>,
    validation: Option<ValidationConfig>,
}

impl SiteConfig {
    async fn resolve_roots(self, directory: &Path) -> Result<Self, ConfigError> {
        Ok(Self {
            roots: if let Some(roots) = &self.roots {
                Some(
                    try_join_all(roots.iter().map(|root| parse_root(root, directory)))
                        .await?
                        .into_iter()
                        .map(String::from)
                        .collect(),
                )
            } else {
                None
            },
            ..self
        })
    }

    fn merge(&mut self, other: Self) {
        if let Some(other) = other.cache {
            if let Some(cache) = &mut self.cache {
                cache.merge(other);
            } else {
                self.cache = Some(other);
            }
        }

        if other.concurrency.is_some() {
            self.concurrency = other.concurrency;
        }

        if other.extend.is_some() {
            self.extend = other.extend;
        }

        if let Some(other) = other.headers {
            if let Some(headers) = &mut self.headers {
                headers.extend(other);
            } else {
                self.headers = Some(other);
            }
        }

        if other.ignore.is_some() {
            self.ignore = other.ignore;
        }

        if let Some(others) = other.ignored_fragments {
            if let Some(patterns) = &mut self.ignored_fragments {
                patterns.extend(others);
                patterns.sort();
                patterns.dedup();
            } else {
                self.ignored_fragments = Some(others);
            }
        }

        if other.max_redirects.is_some() {
            self.max_redirects = other.max_redirects;
        }

        if other.rate_limit.is_some() {
            self.rate_limit = other.rate_limit;
        }

        if other.recurse.is_some() {
            self.recurse = other.recurse;
        }

        if let Some(other) = other.retry {
            if let Some(retry) = &mut self.retry {
                retry.merge(other);
            } else {
                self.retry = Some(other);
            }
        }

        if other.roots.is_some() {
            self.roots = other.roots;
        }

        if other.schemes.is_some() {
            self.schemes = other.schemes;
        }

        if other.statuses.is_some() {
            self.statuses = other.statuses;
        }

        if other.timeout.is_some() {
            self.timeout = other.timeout;
        }

        if let Some(other) = other.validation {
            if let Some(validation) = &mut self.validation {
                validation.merge(other);
            } else {
                self.validation = Some(other);
            }
        }
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CacheConfig {
    max_age: Option<DurationString>,
    stale_while_revalidate: Option<DurationString>,
}

impl CacheConfig {
    const fn merge(&mut self, other: Self) {
        if other.max_age.is_some() {
            self.max_age = other.max_age;
        }

        if other.stale_while_revalidate.is_some() {
            self.stale_while_revalidate = other.stale_while_revalidate;
        }
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ValidationConfig {
    html: Option<MarkupConfig>,
    svg: Option<MarkupConfig>,
}

impl ValidationConfig {
    fn merge(&mut self, other: Self) {
        if let Some(other) = other.html {
            if let Some(html) = &mut self.html {
                html.merge(other);
            } else {
                self.html = Some(other);
            }
        }

        if let Some(other) = other.svg {
            if let Some(svg) = &mut self.svg {
                svg.merge(other);
            } else {
                self.svg = Some(other);
            }
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct MarkupConfig {
    ignored_attributes: Option<Vec<String>>,
    ignored_elements: Option<Vec<String>>,
}

impl MarkupConfig {
    fn merge(&mut self, other: Self) {
        if let Some(other) = other.ignored_attributes {
            if let Some(prefixes) = &mut self.ignored_attributes {
                prefixes.extend(other);
                prefixes.sort();
                prefixes.dedup();
            } else {
                self.ignored_attributes = Some(other);
            }
        }

        if let Some(other) = other.ignored_elements {
            if let Some(prefixes) = &mut self.ignored_elements {
                prefixes.extend(other);
                prefixes.sort();
                prefixes.dedup();
            } else {
                self.ignored_elements = Some(other);
            }
        }
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RateLimitConfig {
    supply: u64,
    window: DurationString,
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RetryConfig {
    count: Option<usize>,
    factor: Option<f64>,
    interval: Option<RetryDurationConfig>,
    statuses: Option<HashSet<u16>>,
}

impl RetryConfig {
    fn merge(&mut self, other: Self) {
        if other.count.is_some() {
            self.count = other.count;
        }

        if other.factor.is_some() {
            self.factor = other.factor;
        }

        if let Some(other) = other.interval {
            if let Some(interval) = &mut self.interval {
                interval.merge(other);
            } else {
                self.interval = Some(other);
            }
        }

        if other.statuses.is_some() {
            self.statuses = other.statuses;
        }
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RetryDurationConfig {
    initial: Option<DurationString>,
    cap: Option<DurationString>,
}

impl RetryDurationConfig {
    const fn merge(&mut self, other: Self) {
        if other.initial.is_some() {
            self.initial = other.initial;
        }

        if other.cap.is_some() {
            self.cap = other.cap;
        }
    }
}
/// Compiles a configuration.
pub fn compile_config(config: SerializableConfig) -> Result<super::Config, ConfigError> {
    let names = sort_site_configs(&config.sites)?;

    let default_name = match &config
        .sites
        .iter()
        .filter(|(_, site)| site.roots.is_none())
        .map(|(name, _)| name.as_str())
        .collect::<Vec<_>>()[..]
    {
        [] => None,
        [name] => Some(*name),
        names => {
            return Err(ConfigError::MultipleDefaultSiteConfigs(
                names.iter().copied().map(ToOwned::to_owned).collect(),
            ));
        }
    };

    let roots = config
        .sites
        .iter()
        .map(|(name, site)| {
            Ok((
                name.as_str(),
                site.roots
                    .iter()
                    .flatten()
                    .map(|root| Url::parse(root))
                    .collect::<Result<Vec<_>, _>>()?,
            ))
        })
        .collect::<Result<HashMap<_, _>, ConfigError>>()?;
    let ignored_links = config
        .sites
        .iter()
        .flat_map(|(name, site)| {
            if site.ignore == Some(true) {
                roots[name.as_str()]
                    .iter()
                    .map(|url| Regex::new(&regex::escape(url.as_str())))
                    .collect()
            } else {
                vec![]
            }
        })
        .collect::<Result<_, _>>()?;
    let included_sites = config
        .sites
        .iter()
        .filter(|(_, site)| !site.ignore.unwrap_or_default())
        .map(|(name, site)| (name.as_str(), site))
        .collect::<HashMap<_, _>>();

    let mut configs = HashMap::<&str, Arc<_>>::default();

    for name in names {
        let Some(site) = included_sites.get(name) else {
            continue;
        };

        configs.insert(
            name,
            compile_site_config(
                (default_name != Some(name)).then_some(name),
                site,
                if let Some(name) = &site.extend {
                    &configs[name.as_str()]
                } else {
                    &DEFAULT_SITE_CONFIG
                },
            )?
            .into(),
        );
    }

    Ok(super::Config::new(
        included_sites
            .keys()
            .filter(|name| configs[**name].recursive())
            .flat_map(|name| &roots[name])
            .cloned()
            .collect(),
        default_name
            .and_then(|name| configs.get(name).cloned())
            .unwrap_or_else(|| DEFAULT_SITE_CONFIG.clone().into()),
        included_sites
            .keys()
            .flat_map(|name| roots[name].iter().map(|root| (root, name.to_owned())))
            .sorted_by_key(|(url, _)| url.host_str())
            .chunk_by(|(url, _)| url.host_str().unwrap_or_default())
            .into_iter()
            .map(|(host, sites)| {
                Ok((
                    host.into(),
                    sites
                        .map(|(url, name)| Ok((url.path().to_owned(), configs[name].clone())))
                        .collect::<Result<_, ConfigError>>()?,
                ))
            })
            .collect::<Result<_, ConfigError>>()?,
    )
    .set_concurrency(super::ConcurrencyConfig {
        global: config.concurrency,
        sites: config
            .sites
            .iter()
            .filter_map(|(name, site)| {
                site.concurrency
                    .map(|concurrency| (name.clone(), concurrency))
            })
            .collect(),
    })
    .set_ignored_links(ignored_links)
    .set_persistent_cache(
        config
            .cache
            .and_then(|cache| cache.persistent)
            .unwrap_or_default(),
    )
    .set_rate_limit(
        super::RateLimitConfig::default()
            .set_global(config.rate_limit.map(|rate_limit| {
                super::SiteRateLimitConfig::new(rate_limit.supply, rate_limit.window.into())
            }))
            .set_sites(
                config
                    .sites
                    .iter()
                    .filter_map(|(name, site)| {
                        site.rate_limit.as_ref().map(|limit| {
                            (
                                name.clone(),
                                super::SiteRateLimitConfig::new(limit.supply, limit.window.into()),
                            )
                        })
                    })
                    .collect(),
            ),
    ))
}

fn compile_site_config(
    id: Option<&str>,
    site: &SiteConfig,
    parent: &super::SiteConfig,
) -> Result<super::SiteConfig, ConfigError> {
    Ok(super::SiteConfig::default()
        .set_id(id.map(Into::into))
        .set_cache(
            super::CacheConfig::default()
                .set_max_age(
                    site.cache
                        .as_ref()
                        .and_then(|cache| cache.max_age.as_deref().copied())
                        .unwrap_or(parent.cache().max_age()),
                )
                .set_stale_while_revalidate(
                    site.cache
                        .as_ref()
                        .and_then(|cache| cache.stale_while_revalidate.as_deref().copied())
                        .unwrap_or(parent.cache().stale_while_revalidate()),
                ),
        )
        .set_headers(
            site.headers
                .as_ref()
                .map(|headers| {
                    headers
                        .iter()
                        .map(|(key, value)| {
                            Ok((HeaderName::try_from(key)?, HeaderValue::try_from(value)?))
                        })
                        .collect::<Result<_, ConfigError>>()
                })
                .transpose()?
                .unwrap_or_else(|| parent.headers().clone()),
        )
        .set_ignored_fragments(compile_patterns(
            &site.ignored_fragments,
            Some(parent.ignored_fragments()),
        )?)
        .set_status(
            site.statuses
                .as_ref()
                .map(|codes| {
                    Ok::<_, ConfigError>(super::StatusConfig::new(
                        codes
                            .iter()
                            .copied()
                            .map(StatusCode::try_from)
                            .collect::<Result<_, _>>()?,
                    ))
                })
                .transpose()?
                .unwrap_or_else(|| parent.status().clone()),
        )
        .set_scheme(
            site.schemes
                .as_ref()
                .cloned()
                .map(super::SchemeConfig::new)
                .unwrap_or(parent.scheme().clone()),
        )
        .set_max_redirects(site.max_redirects.unwrap_or(parent.max_redirects()))
        .set_timeout(site.timeout.as_deref().copied().or(parent.timeout()))
        .set_retry(if let Some(retry) = &site.retry {
            super::RetryConfig::default()
                .set_count(retry.count.unwrap_or(parent.retry().count()))
                .set_factor(retry.factor.unwrap_or(parent.retry().factor()))
                .set_interval(if let Some(duration) = &retry.interval {
                    let parent = parent.retry().interval();

                    super::RetryDurationConfig::default()
                        .set_initial(duration.initial.map(Into::into).unwrap_or(parent.initial()))
                        .set_cap(duration.cap.map(Into::into).or(parent.cap()))
                } else {
                    parent.retry().interval().clone()
                })
                .set_statuses(
                    retry
                        .statuses
                        .as_ref()
                        .map(|codes| {
                            codes
                                .iter()
                                .copied()
                                .map(StatusCode::try_from)
                                .collect::<Result<HashSet<_>, _>>()
                        })
                        .transpose()?
                        .unwrap_or_else(|| parent.retry().statuses().clone()),
                )
                .into()
        } else {
            parent.retry().clone()
        })
        .set_recursive(site.recurse.unwrap_or(parent.recursive()))
        .set_validation(
            super::ValidationConfig::default()
                .set_html(compile_markup_config(
                    site.validation
                        .as_ref()
                        .and_then(|validation| validation.html.as_ref()),
                    parent.validation().html(),
                )?)
                .set_svg(compile_markup_config(
                    site.validation
                        .as_ref()
                        .and_then(|validation| validation.svg.as_ref()),
                    parent.validation().svg(),
                )?),
        ))
}

fn compile_markup_config(
    config: Option<&MarkupConfig>,
    parent: Option<&super::MarkupConfig>,
) -> Result<Option<super::MarkupConfig>, ConfigError> {
    Ok(if let Some(config) = config {
        Some(super::MarkupConfig::new(
            compile_patterns(
                &config.ignored_attributes,
                parent.map(|parent| parent.ignored_attributes()),
            )?,
            compile_patterns(
                &config.ignored_elements,
                parent.map(|parent| parent.ignored_elements()),
            )?,
        ))
    } else {
        parent.cloned()
    })
}

fn compile_patterns(
    patterns: &Option<Vec<String>>,
    parent_patterns: Option<&[Regex]>,
) -> Result<Vec<Regex>, ConfigError> {
    Ok(if let Some(patterns) = patterns {
        patterns
            .iter()
            .map(|string| Regex::new(&format!("^(?:{string})$")))
            .collect::<Result<_, _>>()?
    } else {
        parent_patterns
            .map(|patterns| patterns.to_vec())
            .unwrap_or_default()
    })
}

fn sort_site_configs(sites: &BTreeMap<String, SiteConfig>) -> Result<Vec<&str>, ConfigError> {
    let mut nodes = HashMap::<&str, NodeIndex<DefaultIx>>::default();
    let mut graph = Graph::<&str, ()>::new();

    for name in sites.keys() {
        let index = graph.add_node(name);
        nodes.insert(name.as_str(), index);
    }

    for (name, site) in sites {
        if let Some(parent) = &site.extend {
            let Some(&parent_index) = nodes.get(parent.as_str()) else {
                return Err(ConfigError::MissingParentConfig(parent.to_owned()));
            };

            graph.add_edge(nodes[name.as_str()], parent_index, ());
        }
    }

    let names = BTreeMap::from_iter(nodes.iter().map(|(name, index)| (*index, *name)));
    let mut indices = toposort(&graph, None).map_err(|cycle| {
        let mut components = kosaraju_scc(&graph);

        components.sort_by_key(|component| component.len());

        ConfigError::CircularSiteConfigs(
            components
                .into_iter()
                .rev()
                .find(|component| component.contains(&cycle.node_id()))
                .unwrap()
                .into_iter()
                .map(|id| graph[id].to_owned())
                .collect(),
        )
    })?;

    indices.reverse();

    Ok(indices.into_iter().map(|index| names[&index]).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{
        self, DEFAULT_ACCEPTED_SCHEMES, DEFAULT_ACCEPTED_STATUS_CODES, DEFAULT_MAX_REDIRECTS,
        DEFAULT_TIMEOUT,
    };
    use core::time::Duration;
    use http::HeaderMap;
    use pretty_assertions::assert_eq;
    use std::{
        collections::{HashMap, HashSet},
        path::PathBuf,
    };

    #[test]
    fn compile_empty() {
        let config = compile_config(SerializableConfig {
            extend: None,
            sites: Default::default(),
            concurrency: None,
            cache: None,
            rate_limit: None,
        })
        .unwrap();

        assert_eq!(config.roots().count(), 0);
        assert_eq!(config.ignored_links().count(), 0);
        assert_eq!(config.sites().len(), 0);
        assert!(!config.persistent_cache());
        assert_eq!(config.concurrency(), &Default::default());

        let default = config.default;

        assert_eq!(default.max_redirects(), DEFAULT_MAX_REDIRECTS);
        assert_eq!(default.timeout(), DEFAULT_TIMEOUT.into());
        assert_eq!(default.cache().max_age(), Duration::default());
        assert_eq!(
            default.cache().stale_while_revalidate(),
            Duration::default()
        );

        for status in DEFAULT_ACCEPTED_STATUS_CODES {
            assert!(default.status().accepted(*status));
        }

        for scheme in DEFAULT_ACCEPTED_SCHEMES {
            assert!(default.scheme().accepted(scheme));
        }
    }

    #[test]
    fn compile_default() {
        let config = compile_config(SerializableConfig {
            extend: None,
            sites: [
                (
                    "default".to_owned(),
                    SiteConfig {
                        cache: Some(CacheConfig {
                            max_age: Some(Duration::from_secs(2045).into()),
                            stale_while_revalidate: Some(Duration::from_secs(30).into()),
                        }),
                        concurrency: Some(42),
                        headers: Some([("user-agent".to_owned(), "my-agent".to_owned())].into()),
                        ignored_fragments: Some(vec!["L\\d+".into()]),
                        max_redirects: Some(42),
                        recurse: Some(true),
                        retry: Some(RetryConfig {
                            count: 193.into(),
                            factor: 4.2.into(),
                            interval: RetryDurationConfig {
                                initial: Some(Duration::from_millis(42).into()),
                                cap: Some(Duration::from_secs(42).into()),
                            }
                            .into(),
                            statuses: None,
                        }),
                        schemes: Some(["https".to_owned()].into()),
                        statuses: Some([200, 403, 418].into()),
                        timeout: Some(Duration::from_secs(42).into()),
                        ..Default::default()
                    },
                ),
                (
                    "foo".to_owned(),
                    SiteConfig {
                        extend: Some("default".to_owned()),
                        roots: Some(["https://foo.com/".to_owned()].into()),
                        recurse: Some(true),
                        ..Default::default()
                    },
                ),
            ]
            .into(),
            concurrency: None,
            cache: None,
            rate_limit: None,
        })
        .unwrap();

        assert_eq!(
            config.roots().map(Url::as_str).sorted().collect::<Vec<_>>(),
            vec!["https://foo.com/"]
        );

        let compile_config = |id: Option<&str>| {
            Arc::new(
                config::SiteConfig::default()
                    .set_id(id.map(Into::into))
                    .set_cache(
                        config::CacheConfig::default()
                            .set_max_age(Duration::from_secs(2045))
                            .set_stale_while_revalidate(Duration::from_secs(30)),
                    )
                    .set_headers(HeaderMap::from_iter([(
                        HeaderName::try_from("user-agent").unwrap(),
                        HeaderValue::try_from("my-agent").unwrap(),
                    )]))
                    .set_ignored_fragments(vec![Regex::new("^(?:L\\d+)$").unwrap()])
                    .set_status(config::StatusConfig::new(
                        [
                            StatusCode::try_from(200).unwrap(),
                            StatusCode::try_from(403).unwrap(),
                            StatusCode::try_from(418).unwrap(),
                        ]
                        .into(),
                    ))
                    .set_scheme(config::SchemeConfig::new(["https".to_owned()].into()))
                    .set_max_redirects(42)
                    .set_timeout(Duration::from_secs(42).into())
                    .set_retry(
                        config::RetryConfig::default()
                            .set_count(193)
                            .set_factor(4.2)
                            .set_interval(
                                config::RetryDurationConfig::default()
                                    .set_initial(Duration::from_millis(42))
                                    .set_cap(Duration::from_secs(42).into()),
                            )
                            .into(),
                    )
                    .set_recursive(true),
            )
        };

        assert_eq!(config.default, compile_config(None));

        let paths = &config.sites().get("foo.com").unwrap();

        assert_eq!(
            paths.as_slice(),
            &[("/".into(), compile_config("foo".into()))]
        );
    }

    #[test]
    fn compile_default_site_config_with_extend() {
        let config = compile_config(SerializableConfig {
            extend: None,
            sites: [
                (
                    "base".to_owned(),
                    SiteConfig {
                        roots: Some(Default::default()),
                        statuses: Some([200, 403].into()),
                        timeout: Some(Duration::from_secs(42).into()),
                        ..Default::default()
                    },
                ),
                (
                    "default".to_owned(),
                    SiteConfig {
                        extend: Some("base".to_owned()),
                        statuses: Some([200].into()),
                        ..Default::default()
                    },
                ),
            ]
            .into(),
            concurrency: None,
            cache: None,
            rate_limit: None,
        })
        .unwrap();

        assert_eq!(config.default.id(), None);
        assert_eq!(config.default.timeout(), Some(Duration::from_secs(42)));
        assert!(config.default.status().accepted(StatusCode::OK));
        assert!(!config.default.status().accepted(StatusCode::FORBIDDEN));
    }

    #[test]
    fn compile_ignored_fragments_with_extend() {
        let config = compile_config(SerializableConfig {
            sites: [
                (
                    "base".to_owned(),
                    SiteConfig {
                        ignored_fragments: Some(vec!["L\\d+".into()]),
                        ..Default::default()
                    },
                ),
                (
                    "foo".to_owned(),
                    SiteConfig {
                        extend: Some("base".to_owned()),
                        roots: Some(["https://foo.com/".to_owned()].into()),
                        ..Default::default()
                    },
                ),
                (
                    "bar".to_owned(),
                    SiteConfig {
                        extend: Some("base".to_owned()),
                        ignored_fragments: Some(vec!["line-.*".into()]),
                        roots: Some(["https://bar.com/".to_owned()].into()),
                        ..Default::default()
                    },
                ),
            ]
            .into(),
            ..Default::default()
        })
        .unwrap();

        assert_eq!(
            config.sites().get("foo.com").unwrap()[0]
                .1
                .ignored_fragments()
                .iter()
                .map(Regex::as_str)
                .collect::<Vec<_>>(),
            ["^(?:L\\d+)$"]
        );
        assert_eq!(
            config.sites().get("bar.com").unwrap()[0]
                .1
                .ignored_fragments()
                .iter()
                .map(Regex::as_str)
                .collect::<Vec<_>>(),
            ["^(?:line-.*)$"]
        );
    }

    #[test]
    fn compile_recursion_with_extend() {
        let config = compile_config(SerializableConfig {
            sites: [
                (
                    "base".to_owned(),
                    SiteConfig {
                        recurse: Some(true),
                        ..Default::default()
                    },
                ),
                (
                    "foo".to_owned(),
                    SiteConfig {
                        extend: Some("base".to_owned()),
                        roots: Some(["https://foo.com/".to_owned()].into()),
                        ..Default::default()
                    },
                ),
                (
                    "bar".to_owned(),
                    SiteConfig {
                        extend: Some("base".to_owned()),
                        recurse: Some(false),
                        roots: Some(["https://foo.com/bar".to_owned()].into()),
                        ..Default::default()
                    },
                ),
                (
                    "baz".to_owned(),
                    SiteConfig {
                        extend: Some("bar".to_owned()),
                        roots: Some(["https://foo.com/baz".to_owned()].into()),
                        ..Default::default()
                    },
                ),
            ]
            .into(),
            ..Default::default()
        })
        .unwrap();

        assert_eq!(
            config.roots().map(Url::as_str).collect::<Vec<_>>(),
            ["https://foo.com/"]
        );
        assert_eq!(
            config
                .sites()
                .get("foo.com")
                .unwrap()
                .iter()
                .map(|(path, site)| (path.as_str(), site.recursive()))
                .sorted()
                .collect::<Vec<_>>(),
            [("/", true), ("/bar", false), ("/baz", false)]
        );
    }

    #[test]
    fn compile_ignored_default_site_config() {
        let config = compile_config(SerializableConfig {
            extend: None,
            sites: [(
                "default".to_owned(),
                SiteConfig {
                    ignore: Some(true),
                    timeout: Some(Duration::from_secs(42).into()),
                    ..Default::default()
                },
            )]
            .into(),
            concurrency: None,
            cache: None,
            rate_limit: None,
        })
        .unwrap();

        assert_eq!(config.default.timeout(), DEFAULT_TIMEOUT.into());
    }

    #[test]
    fn compile_root_sites() {
        let config = compile_config(SerializableConfig {
            extend: None,
            sites: [
                (
                    "foo".to_owned(),
                    SiteConfig {
                        roots: Some(["https://foo.com/".to_owned()].into()),
                        recurse: Some(true),
                        ..Default::default()
                    },
                ),
                (
                    "foo_sub".to_owned(),
                    SiteConfig {
                        roots: Some(["https://foo.com/foo".to_owned()].into()),
                        recurse: Some(true),
                        ..Default::default()
                    },
                ),
                (
                    "foo_ignored".to_owned(),
                    SiteConfig {
                        roots: Some(["https://foo.com/bar".to_owned()].into()),
                        ignore: Some(true),
                        ..Default::default()
                    },
                ),
                (
                    "bar".to_owned(),
                    SiteConfig {
                        roots: Some(["https://bar.com/".to_owned()].into()),
                        recurse: Some(true),
                        ..Default::default()
                    },
                ),
            ]
            .into(),
            concurrency: None,
            cache: None,
            rate_limit: None,
        })
        .unwrap();

        assert_eq!(
            config.roots().map(Url::as_str).sorted().collect::<Vec<_>>(),
            vec![
                "https://bar.com/",
                "https://foo.com/",
                "https://foo.com/foo",
            ]
        );
        assert_eq!(
            config.sites().keys().sorted().collect::<Vec<_>>(),
            ["bar.com", "foo.com"]
        );
        assert_eq!(
            config
                .sites()
                .get("foo.com")
                .unwrap()
                .iter()
                .map(|(path, _)| path.as_str())
                .sorted()
                .collect::<Vec<_>>(),
            vec!["/", "/foo"]
        );
        assert_eq!(config.ignored_links().count(), 1);
    }

    #[test]
    fn compile_file_root_sites() {
        let config = compile_config(SerializableConfig {
            extend: None,
            sites: [
                (
                    "foo".to_owned(),
                    SiteConfig {
                        roots: Some(["file:///foo/README.md".to_owned()].into()),
                        recurse: Some(true),
                        ..Default::default()
                    },
                ),
                (
                    "bar".to_owned(),
                    SiteConfig {
                        roots: Some(["file:///foo/bar/".to_owned()].into()),
                        ignore: Some(true),
                        ..Default::default()
                    },
                ),
            ]
            .into(),
            concurrency: None,
            cache: None,
            rate_limit: None,
        })
        .unwrap();

        assert_eq!(
            config.roots().map(Url::as_str).collect::<Vec<_>>(),
            vec!["file:///foo/README.md"]
        );
        assert_eq!(config.sites().keys().collect::<Vec<_>>(), [""]);
        assert_eq!(
            config
                .site(&Url::parse("file:///foo/README.md").unwrap())
                .id(),
            Some(&"foo".into())
        );
        assert_eq!(
            config
                .ignored_links()
                .map(Regex::as_str)
                .collect::<Vec<_>>(),
            [regex::escape("file:///foo/bar/")]
        );
    }

    #[test]
    fn compile_ignored_sites() {
        let config = compile_config(SerializableConfig {
            extend: None,
            sites: [
                (
                    "foo".to_owned(),
                    SiteConfig {
                        roots: Some(["https://foo.com/".to_owned()].into()),
                        recurse: Some(true),
                        ..Default::default()
                    },
                ),
                (
                    "foo_sub".to_owned(),
                    SiteConfig {
                        roots: Some(["https://foo.com/foo".to_owned()].into()),
                        recurse: Some(true),
                        ..Default::default()
                    },
                ),
                (
                    "foo_ignored".to_owned(),
                    SiteConfig {
                        roots: Some(["https://foo.com/bar".to_owned()].into()),
                        ignore: Some(true),
                        ..Default::default()
                    },
                ),
                (
                    "foo_net".to_owned(),
                    SiteConfig {
                        roots: Some(["https://foo.net/".to_owned()].into()),
                        ignore: Some(true),
                        ..Default::default()
                    },
                ),
            ]
            .into(),
            concurrency: None,
            cache: None,
            rate_limit: None,
        })
        .unwrap();

        assert_eq!(
            config
                .ignored_links()
                .map(Regex::as_str)
                .sorted()
                .collect::<Vec<_>>(),
            [
                regex::escape("https://foo.com/bar"),
                regex::escape("https://foo.net/"),
            ]
        );
    }

    #[test]
    fn compile_non_root_site_config() {
        let config = compile_config(SerializableConfig {
            extend: None,
            sites: [
                (
                    "foo".to_owned(),
                    SiteConfig {
                        roots: Some(["https://foo.com/".to_owned()].into()),
                        recurse: Some(true),
                        ..Default::default()
                    },
                ),
                (
                    "bar".to_owned(),
                    SiteConfig {
                        roots: Some(["https://bar.com/".to_owned()].into()),
                        statuses: Some([200, 201].into()),
                        ..Default::default()
                    },
                ),
            ]
            .into(),
            concurrency: None,
            cache: None,
            rate_limit: None,
        })
        .unwrap();

        assert_eq!(
            config.roots().map(Url::as_str).sorted().collect::<Vec<_>>(),
            vec!["https://foo.com/",]
        );
        assert_eq!(config.ignored_links().count(), 0);
        assert_eq!(
            config.sites().keys().sorted().collect::<Vec<_>>(),
            vec!["bar.com", "foo.com"]
        );
    }

    #[test]
    fn compile_invalid_header_name() {
        let config = SerializableConfig {
            extend: None,
            sites: [(
                "default".to_owned(),
                SiteConfig {
                    headers: Some(HashMap::from([(
                        "invalid header".to_owned(),
                        "x".to_owned(),
                    )])),
                    ..Default::default()
                },
            )]
            .into(),
            concurrency: None,
            cache: None,
            rate_limit: None,
        };

        assert!(matches!(
            compile_config(config),
            Err(ConfigError::HttpInvalidHeaderName(_))
        ));
    }

    #[test]
    fn compile_invalid_header_value() {
        let config = SerializableConfig {
            extend: None,
            sites: [(
                "default".to_owned(),
                SiteConfig {
                    headers: Some(HashMap::from([(
                        "user-agent".to_owned(),
                        "\u{0}".to_owned(),
                    )])),
                    ..Default::default()
                },
            )]
            .into(),
            concurrency: None,
            cache: None,
            rate_limit: None,
        };

        assert!(matches!(
            compile_config(config),
            Err(ConfigError::HttpInvalidHeaderValue(_))
        ));
    }

    #[test]
    fn compile_invalid_status_code() {
        let config = SerializableConfig {
            extend: None,
            sites: [(
                "default".to_owned(),
                SiteConfig {
                    statuses: Some(HashSet::from([99u16])),
                    ..Default::default()
                },
            )]
            .into(),
            concurrency: None,
            cache: None,
            rate_limit: None,
        };

        assert!(matches!(
            compile_config(config),
            Err(ConfigError::HttpInvalidStatus(_))
        ));
    }

    #[test]
    fn compile_invalid_ignored_fragment_pattern() {
        let config = SerializableConfig {
            sites: [(
                "default".to_owned(),
                SiteConfig {
                    ignored_fragments: Some(vec!["(".into()]),
                    ..Default::default()
                },
            )]
            .into(),
            ..Default::default()
        };

        assert!(matches!(compile_config(config), Err(ConfigError::Regex(_))));
    }

    #[test]
    fn compile_concurrency() {
        let config = SerializableConfig {
            extend: None,
            sites: [(
                "foo".to_owned(),
                SiteConfig {
                    concurrency: Some(42),
                    ..Default::default()
                },
            )]
            .into(),
            concurrency: Some(2045),
            cache: None,
            rate_limit: None,
        };

        assert_eq!(
            compile_config(config).unwrap().concurrency(),
            &config::ConcurrencyConfig {
                global: Some(2045),
                sites: [("foo".into(), 42)].into(),
            }
        );
    }

    #[test]
    fn compile_rate_limit() {
        let config = SerializableConfig {
            extend: None,
            sites: [(
                "foo".to_owned(),
                SiteConfig {
                    rate_limit: Some(RateLimitConfig {
                        supply: 123,
                        window: Duration::from_millis(456).into(),
                    }),
                    ..Default::default()
                },
            )]
            .into(),
            concurrency: Some(2045),
            cache: None,
            rate_limit: Some(RateLimitConfig {
                supply: 42,
                window: Duration::from_millis(2045).into(),
            }),
        };

        assert_eq!(
            compile_config(config).unwrap().rate_limit(),
            &config::RateLimitConfig::default()
                .set_global(
                    config::SiteRateLimitConfig::new(42, Duration::from_millis(2045)).into()
                )
                .set_sites(
                    [(
                        "foo".into(),
                        config::SiteRateLimitConfig::new(123, Duration::from_millis(456))
                    )]
                    .into()
                )
        );
    }

    #[test]
    fn compile_global_cache_config() {
        let config = SerializableConfig {
            extend: None,
            sites: Default::default(),
            concurrency: None,
            cache: Some(GlobalCacheConfig {
                persistent: Some(true),
            }),
            rate_limit: None,
        };

        assert!(compile_config(config).unwrap().persistent_cache());
    }

    #[test]
    fn compile_parent_site_config_with_empty_roots() {
        let config = compile_config(SerializableConfig {
            extend: None,
            sites: [
                (
                    "foo".to_owned(),
                    SiteConfig {
                        recurse: Some(true),
                        roots: Some(Default::default()),
                        ..Default::default()
                    },
                ),
                (
                    "bar".to_owned(),
                    SiteConfig {
                        extend: Some("foo".into()),
                        roots: Some(["https://bar.com/".to_owned()].into()),
                        ..Default::default()
                    },
                ),
            ]
            .into(),
            concurrency: None,
            cache: None,
            rate_limit: None,
        })
        .unwrap();

        assert_eq!(
            config.roots().map(Url::as_str).sorted().collect::<Vec<_>>(),
            vec!["https://bar.com/",]
        );
        assert_eq!(
            config.sites().keys().sorted().collect::<Vec<_>>(),
            ["bar.com"]
        );
        assert_eq!(
            config
                .sites()
                .get("bar.com")
                .unwrap()
                .iter()
                .map(|(path, _)| path.as_str())
                .sorted()
                .collect::<Vec<_>>(),
            ["/"]
        );
        assert_eq!(config.default.as_ref(), &*DEFAULT_SITE_CONFIG);
    }

    #[test]
    fn compile_circular_site_configs() {
        let result = compile_config(SerializableConfig {
            extend: None,
            sites: [
                (
                    "foo".to_owned(),
                    SiteConfig {
                        extend: Some("bar".into()),
                        recurse: Some(true),
                        ..Default::default()
                    },
                ),
                (
                    "bar".to_owned(),
                    SiteConfig {
                        extend: Some("foo".into()),
                        roots: Some(["https://bar.com/".to_owned()].into()),
                        ..Default::default()
                    },
                ),
            ]
            .into(),
            concurrency: None,
            cache: None,
            rate_limit: None,
        });

        assert!(matches!(
            result,
            Err(ConfigError::CircularSiteConfigs(names))
            if names == ["bar", "foo"]
        ));
    }

    #[test]
    fn compile_missing_parent_site_config() {
        let result = compile_config(SerializableConfig {
            extend: None,
            sites: [(
                "foo".to_owned(),
                SiteConfig {
                    extend: Some("missing".into()),
                    roots: Some(["https://foo.com/".to_owned()].into()),
                    ..Default::default()
                },
            )]
            .into(),
            concurrency: None,
            cache: None,
            rate_limit: None,
        });

        assert!(matches!(result, Err(ConfigError::MissingParentConfig(name)) if name == "missing"));
    }

    #[test]
    fn compile_multiple_default_site_configs() {
        let result = compile_config(SerializableConfig {
            extend: None,
            sites: [
                ("foo".to_owned(), SiteConfig::default()),
                ("bar".to_owned(), SiteConfig::default()),
            ]
            .into(),
            concurrency: None,
            cache: None,
            rate_limit: None,
        });

        assert!(matches!(
            result,
            Err(ConfigError::MultipleDefaultSiteConfigs(names)) if names == ["bar", "foo"]
        ));
    }

    #[test]
    fn compile_relative_root() {
        let result = compile_config(SerializableConfig {
            extend: None,
            sites: [(
                "foo".to_owned(),
                SiteConfig {
                    roots: Some(["README.md".to_owned()].into()),
                    recurse: Some(true),
                    ..Default::default()
                },
            )]
            .into(),
            concurrency: None,
            cache: None,
            rate_limit: None,
        });

        assert!(matches!(
            result,
            Err(ConfigError::UrlParse(
                url::ParseError::RelativeUrlWithoutBase
            ))
        ));
    }

    #[test]
    fn compile_non_recursive_root_not_included() {
        let config = compile_config(SerializableConfig {
            extend: None,
            sites: [(
                "foo".to_owned(),
                SiteConfig {
                    roots: Some(["https://foo.com/".to_owned()].into()),
                    recurse: Some(false),
                    ..Default::default()
                },
            )]
            .into(),
            concurrency: None,
            cache: None,
            rate_limit: None,
        })
        .unwrap();

        assert_eq!(config.roots().count(), 0);
        assert!(config.sites().contains_key("foo.com"));
    }

    mod resolve_roots {
        use super::*;
        use pretty_assertions::assert_eq;

        async fn resolve(
            roots: Option<HashSet<String>>,
        ) -> Result<Option<HashSet<String>>, ConfigError> {
            Ok(SerializableConfig {
                extend: None,
                concurrency: None,
                cache: None,
                rate_limit: None,
                sites: [(
                    "foo".to_owned(),
                    SiteConfig {
                        roots,
                        ..Default::default()
                    },
                )]
                .into(),
            }
            .resolve_roots(Path::new("/bar"))
            .await?
            .sites
            .remove("foo")
            .unwrap()
            .roots)
        }

        #[tokio::test]
        async fn resolve_no_root() {
            assert_eq!(resolve(None).await.unwrap(), None);
        }

        #[tokio::test]
        async fn resolve_empty_roots() {
            assert_eq!(
                resolve(Some(Default::default())).await.unwrap(),
                Some(Default::default())
            );
        }

        #[tokio::test]
        async fn resolve_url() {
            assert_eq!(
                resolve(Some(["https://foo.com".to_owned()].into()))
                    .await
                    .unwrap(),
                Some(["https://foo.com/".to_owned()].into())
            );
        }

        #[tokio::test]
        async fn resolve_path() {
            assert_eq!(
                resolve(Some(["foo.md".to_owned()].into())).await.unwrap(),
                Some(["file:///bar/foo.md".to_owned()].into())
            );
        }

        #[tokio::test]
        async fn resolve_url_and_path() {
            assert_eq!(
                resolve(Some(
                    ["https://foo.com/".to_owned(), "foo.md".to_owned()].into()
                ))
                .await
                .unwrap(),
                Some(
                    [
                        "https://foo.com/".to_owned(),
                        "file:///bar/foo.md".to_owned()
                    ]
                    .into()
                )
            );
        }

        #[tokio::test]
        async fn resolve_invalid_url() {
            assert!(matches!(
                resolve(Some(["https://".to_owned()].into())).await,
                Err(ConfigError::UrlParse(url::ParseError::EmptyHost))
            ));
        }
    }

    mod merge {
        use super::*;
        use pretty_assertions::assert_eq;

        #[test]
        fn merge_maps_and_scalars() {
            let mut config = SerializableConfig {
                extend: Some(PathBuf::from("base.toml")),
                concurrency: Some(1),
                cache: Some(GlobalCacheConfig {
                    persistent: Some(false),
                }),
                rate_limit: Some(RateLimitConfig {
                    supply: 1,
                    window: Duration::from_secs(1).into(),
                }),
                sites: [(
                    "example".to_owned(),
                    SiteConfig {
                        cache: Some(CacheConfig {
                            max_age: Some(Duration::from_secs(5).into()),
                            stale_while_revalidate: Some(Duration::from_secs(7).into()),
                        }),
                        concurrency: Some(4),
                        headers: Some([("user-agent".to_owned(), "base".to_owned())].into()),
                        ..Default::default()
                    },
                )]
                .into(),
            };

            config.merge(SerializableConfig {
                extend: Some(PathBuf::from("update.toml")),
                concurrency: Some(2),
                cache: Some(GlobalCacheConfig {
                    persistent: Some(true),
                }),
                rate_limit: Some(RateLimitConfig {
                    supply: 2,
                    window: Duration::from_secs(2).into(),
                }),
                sites: [
                    (
                        "example".to_owned(),
                        SiteConfig {
                            cache: Some(CacheConfig {
                                max_age: None,
                                stale_while_revalidate: None,
                            }),
                            concurrency: Some(8),
                            headers: Some(
                                [
                                    ("user-agent".to_owned(), "updated".to_owned()),
                                    ("accept".to_owned(), "text/plain".to_owned()),
                                ]
                                .into(),
                            ),
                            ..Default::default()
                        },
                    ),
                    (
                        "other".to_owned(),
                        SiteConfig {
                            ignore: Some(true),
                            ..Default::default()
                        },
                    ),
                ]
                .into(),
            });

            assert_eq!(config.extend, Some("base.toml".into()));
            assert_eq!(config.concurrency, Some(2));
            assert!(config.cache.as_ref().unwrap().persistent.unwrap());
            assert_eq!(config.rate_limit.as_ref().unwrap().supply, 2);
            assert_eq!(
                config.rate_limit.as_ref().unwrap().window.clone(),
                DurationString::from(Duration::from_secs(2))
            );

            let site = config.sites.get("example").unwrap();

            assert_eq!(site.concurrency, Some(8));
            assert_eq!(
                site.cache
                    .as_ref()
                    .unwrap()
                    .max_age
                    .as_deref()
                    .copied()
                    .unwrap(),
                Duration::from_secs(5)
            );
            assert_eq!(
                site.cache
                    .as_ref()
                    .unwrap()
                    .stale_while_revalidate
                    .as_deref()
                    .copied()
                    .unwrap(),
                Duration::from_secs(7)
            );

            let headers = site.headers.as_ref().unwrap();

            assert_eq!(headers.get("user-agent").unwrap(), "updated");
            assert_eq!(headers.get("accept").unwrap(), "text/plain");
            assert!(config.sites.contains_key("other"));
        }

        #[test]
        fn merge_arrays() {
            let mut config = SerializableConfig {
                extend: None,
                concurrency: None,
                cache: None,
                rate_limit: None,
                sites: [(
                    "example".to_owned(),
                    SiteConfig {
                        roots: Some(["https://base.example/".to_owned()].into()),
                        schemes: Some(["http".to_owned(), "https".to_owned()].into()),
                        statuses: Some([200, 404].into()),
                        ..Default::default()
                    },
                )]
                .into(),
            };

            config.merge(SerializableConfig {
                extend: None,
                concurrency: None,
                cache: None,
                rate_limit: None,
                sites: [(
                    "example".to_owned(),
                    SiteConfig {
                        roots: Some(["https://update.example/".to_owned()].into()),
                        schemes: Some(["https".to_owned()].into()),
                        statuses: Some([500].into()),
                        ..Default::default()
                    },
                )]
                .into(),
            });
            let site = config.sites.get("example").unwrap();

            assert_eq!(
                site.roots.as_ref().unwrap(),
                &HashSet::from(["https://update.example/".to_owned()])
            );
            assert_eq!(
                site.schemes.as_ref().unwrap(),
                &HashSet::from(["https".to_owned()])
            );
            assert_eq!(site.statuses.as_ref().unwrap(), &HashSet::from([500]));
        }

        #[test]
        fn merge_unset_fields() {
            let mut config = SerializableConfig {
                extend: Some(PathBuf::from("base.toml")),
                concurrency: Some(1),
                cache: Some(GlobalCacheConfig {
                    persistent: Some(true),
                }),
                rate_limit: Some(RateLimitConfig {
                    supply: 1,
                    window: Duration::from_secs(1).into(),
                }),
                sites: [(
                    "example".to_owned(),
                    SiteConfig {
                        max_redirects: Some(5),
                        retry: Some(RetryConfig {
                            count: Some(1),
                            factor: Some(1.0),
                            interval: Some(RetryDurationConfig {
                                initial: Some(Duration::from_secs(1).into()),
                                cap: Some(Duration::from_secs(5).into()),
                            }),
                            statuses: None,
                        }),
                        timeout: Some(Duration::from_secs(4).into()),
                        ..Default::default()
                    },
                )]
                .into(),
            };

            config.merge(SerializableConfig {
                extend: None,
                concurrency: None,
                cache: Some(GlobalCacheConfig { persistent: None }),
                rate_limit: None,
                sites: [(
                    "example".to_owned(),
                    SiteConfig {
                        max_redirects: None,
                        retry: Some(RetryConfig {
                            count: None,
                            factor: Some(2.0),
                            interval: Some(RetryDurationConfig {
                                initial: None,
                                cap: Some(Duration::from_secs(9).into()),
                            }),
                            statuses: None,
                        }),
                        timeout: None,
                        ..Default::default()
                    },
                )]
                .into(),
            });

            assert_eq!(config.extend, Some("base.toml".into()));
            assert_eq!(config.concurrency, Some(1));
            assert!(config.cache.as_ref().unwrap().persistent.unwrap());
            assert_eq!(config.rate_limit.as_ref().unwrap().supply, 1);

            let site = config.sites.get("example").unwrap();

            assert_eq!(site.max_redirects, Some(5));
            assert_eq!(
                site.timeout.as_deref().copied().unwrap(),
                Duration::from_secs(4)
            );

            let retry = site.retry.as_ref().unwrap();

            assert_eq!(retry.count.unwrap(), 1);
            assert_eq!(retry.factor.unwrap(), 2.0);

            let interval = retry.interval.as_ref().unwrap();

            assert_eq!(
                interval.initial.as_deref().copied().unwrap(),
                Duration::from_secs(1)
            );
            assert_eq!(
                interval.cap.as_deref().copied().unwrap(),
                Duration::from_secs(9)
            );
        }

        #[test]
        fn merge_ignored_fragments() {
            let mut config = SiteConfig {
                ignored_fragments: Some(vec!["foo".into()]),
                ..Default::default()
            };

            config.merge(SiteConfig {
                ignored_fragments: Some(vec!["bar".into(), "foo".into()]),
                ..Default::default()
            });

            assert_eq!(
                config.ignored_fragments.unwrap(),
                vec!["bar".to_string(), "foo".to_string()]
            );
        }

        #[test]
        fn merge_empty_sets() {
            let mut config = SerializableConfig {
                sites: [(
                    "example".to_owned(),
                    SiteConfig {
                        roots: Some(["https://base.example/".to_owned()].into()),
                        schemes: Some(["https".to_owned()].into()),
                        statuses: Some([200].into()),
                        ..Default::default()
                    },
                )]
                .into(),
                ..Default::default()
            };

            config.merge(SerializableConfig {
                sites: [(
                    "example".to_owned(),
                    SiteConfig {
                        roots: Some(Default::default()),
                        schemes: Some(Default::default()),
                        statuses: Some(Default::default()),
                        ..Default::default()
                    },
                )]
                .into(),
                ..Default::default()
            });

            let site = config.sites.get("example").unwrap();

            assert!(site.roots.as_ref().unwrap().is_empty());
            assert!(site.schemes.as_ref().unwrap().is_empty());
            assert!(site.statuses.as_ref().unwrap().is_empty());
        }

        #[test]
        fn compile_validation() {
            let config = compile_config(SerializableConfig {
                sites: [(
                    "foo".to_owned(),
                    SiteConfig {
                        roots: Some(["https://foo.com/".to_owned()].into()),
                        validation: Some(ValidationConfig {
                            html: Some(MarkupConfig::default()),
                            ..Default::default()
                        }),
                        ..Default::default()
                    },
                )]
                .into(),
                ..Default::default()
            })
            .unwrap();

            assert_eq!(
                config.sites().get("foo.com").unwrap()[0]
                    .1
                    .validation()
                    .html(),
                Some(&config::MarkupConfig::default())
            );
        }

        #[test]
        fn merge_validation_config() {
            let mut config = ValidationConfig {
                html: Some(MarkupConfig {
                    ignored_attributes: Some(vec!["a-".into()]),
                    ignored_elements: Some(vec!["x-".into()]),
                }),
                ..Default::default()
            };

            config.merge(ValidationConfig {
                html: Some(MarkupConfig {
                    ignored_attributes: Some(vec!["b-".into()]),
                    ignored_elements: Some(vec!["y-".into()]),
                }),
                svg: Some(MarkupConfig::default()),
            });

            assert_eq!(
                config
                    .html
                    .as_ref()
                    .unwrap()
                    .ignored_attributes
                    .as_ref()
                    .unwrap(),
                &vec!["a-".to_string(), "b-".to_string()]
            );
            assert_eq!(
                config
                    .html
                    .as_ref()
                    .unwrap()
                    .ignored_elements
                    .as_ref()
                    .unwrap(),
                &vec!["x-".to_string(), "y-".to_string()]
            );
            assert!(config.svg.is_some());
        }

        #[test]
        fn compile_markup_config_with_regex_wrapping() {
            let config = MarkupConfig {
                ignored_attributes: Some(vec!["data-.*".into(), "align".into()]),
                ignored_elements: Some(vec!["sl-.*".into(), "div".into()]),
            };

            let compiled = compile_markup_config(Some(&config), None).unwrap().unwrap();

            let attributes = compiled.ignored_attributes();
            assert_eq!(attributes.len(), 2);
            assert_eq!(attributes[0].as_str(), "^(?:data-.*)$");
            assert_eq!(attributes[1].as_str(), "^(?:align)$");

            let elements = compiled.ignored_elements();
            assert_eq!(elements.len(), 2);
            assert_eq!(elements[0].as_str(), "^(?:sl-.*)$");
            assert_eq!(elements[1].as_str(), "^(?:div)$");
        }

        #[test]
        fn compile_markup_config_with_inheritance() {
            let parent = crate::config::MarkupConfig::new(
                vec![Regex::new("^(?:parent-attr)$").unwrap()],
                vec![Regex::new("^(?:parent-el)$").unwrap()],
            );

            // Inherit from parent
            let compiled = compile_markup_config(Some(&MarkupConfig::default()), Some(&parent))
                .unwrap()
                .unwrap();

            assert_eq!(
                compiled.ignored_attributes()[0].as_str(),
                "^(?:parent-attr)$"
            );
            assert_eq!(compiled.ignored_elements()[0].as_str(), "^(?:parent-el)$");

            // Override parent
            let config = MarkupConfig {
                ignored_attributes: Some(vec!["child-attr".into()]),
                ignored_elements: Some(vec!["child-el".into()]),
            };
            let compiled = compile_markup_config(Some(&config), Some(&parent))
                .unwrap()
                .unwrap();

            assert_eq!(
                compiled.ignored_attributes()[0].as_str(),
                "^(?:child-attr)$"
            );
            assert_eq!(compiled.ignored_elements()[0].as_str(), "^(?:child-el)$");
        }

        #[test]
        fn compile_retry_statuses() {
            let config = compile_config(SerializableConfig {
                sites: [(
                    "foo".to_owned(),
                    SiteConfig {
                        roots: Some(["https://foo.com/".to_owned()].into()),
                        retry: Some(RetryConfig {
                            statuses: Some([429, 503].into()),
                            ..Default::default()
                        }),
                        ..Default::default()
                    },
                )]
                .into(),
                ..Default::default()
            })
            .unwrap();

            assert_eq!(
                config.sites().get("foo.com").unwrap()[0]
                    .1
                    .retry()
                    .statuses(),
                &HashSet::from([
                    StatusCode::TOO_MANY_REQUESTS,
                    StatusCode::SERVICE_UNAVAILABLE
                ])
            );
        }

        #[test]
        fn merge_retry_statuses() {
            let mut config = RetryConfig {
                statuses: Some([429].into()),
                ..Default::default()
            };

            config.merge(RetryConfig {
                statuses: Some([503].into()),
                ..Default::default()
            });

            assert_eq!(config.statuses.unwrap(), HashSet::from([503]));
        }
    }
}

mod error;
mod serde;
mod toml;

pub use self::{
    error::ConfigError,
    serde::{SerializableConfig, compile_config},
    toml::read_config,
};
use crate::web_validator::FILE_SCHEME;
use alloc::sync::Arc;
use core::{cmp::Reverse, time::Duration};
use http::{HeaderMap, StatusCode};
use regex::Regex;
use rlimit::{Resource, getrlimit};
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
};
use tokio::fs::canonicalize;
use url::{ParseError, Url};

/// Default accepted URL schemes.
pub const DEFAULT_ACCEPTED_SCHEMES: &[&str] = &["http", "https"];
/// Default accepted HTTP status codes.
pub const DEFAULT_ACCEPTED_STATUS_CODES: &[StatusCode] = &[StatusCode::OK];
/// A default number of maximum redirects.
pub const DEFAULT_MAX_REDIRECTS: usize = 16;
/// A default HTTP timeout.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);

const DEFAULT_MINIMUM_CONCURRENCY: usize = 256;

/// Returns a default concurrency.
pub fn default_concurrency() -> usize {
    getrlimit(Resource::NOFILE)
        .map(|(count, _)| (count / 2) as _)
        .unwrap_or(DEFAULT_MINIMUM_CONCURRENCY)
}

/// Parses a root as a URL or a file path relative to a directory.
///
/// It also resolves symbolic links in paths of existing local files.
pub async fn parse_root(root: &str, directory: &Path) -> Result<Url, ParseError> {
    let mut url = match Url::parse(root) {
        // We parse a file URL again to normalize parent directories in it.
        Err(ParseError::RelativeUrlWithoutBase) => Url::parse(
            if root.ends_with('/') {
                Url::from_directory_path(directory.join(root))
            } else {
                Url::from_file_path(directory.join(root))
            }
            .map_err(|()| ParseError::RelativeUrlWithoutBase)?
            .as_str(),
        )?,
        result => result?,
    };

    // We identify local files by their real paths. We keep paths we cannot
    // resolve so that validation reports them.
    if url.scheme() == FILE_SCHEME
        && let Ok(path) = url.to_file_path()
        && let Ok(path) = canonicalize(path).await
        && let Ok(canonical_url) = if url.path().ends_with('/') {
            Url::from_directory_path(path)
        } else {
            Url::from_file_path(path)
        }
    {
        url.set_path(canonical_url.path());
    }

    Ok(url)
}

/// A validation configuration.
#[derive(Clone, Debug)]
pub struct Config {
    roots: Vec<Url>,
    ignored_links: Vec<Regex>,
    default: Arc<SiteConfig>,
    sites: HashMap<String, Vec<(String, Arc<SiteConfig>)>>,
    concurrency: ConcurrencyConfig,
    persistent_cache: bool,
    rate_limit: RateLimitConfig,
    root_directory: Option<PathBuf>,
}

impl Config {
    /// Creates a configuration.
    pub fn new(
        roots: Vec<Url>,
        default: Arc<SiteConfig>,
        sites: HashMap<String, HashMap<String, Arc<SiteConfig>>>,
    ) -> Self {
        Self {
            roots,
            ignored_links: Default::default(),
            default,
            sites: sites
                .into_iter()
                .map(|(host, value)| {
                    let mut paths = value.into_iter().collect::<Vec<_>>();
                    paths.sort_by_key(|(path, _)| Reverse(path.clone()));
                    (host, paths)
                })
                .collect(),
            concurrency: Default::default(),
            persistent_cache: false,
            rate_limit: Default::default(),
            root_directory: None,
        }
    }

    /// Returns root URLs.
    pub fn roots(&self) -> impl Iterator<Item = &Url> {
        self.roots.iter()
    }

    /// Returns ignored link patterns.
    pub fn ignored_links(&self) -> impl Iterator<Item = &Regex> {
        self.ignored_links.iter()
    }

    /// Returns sites.
    pub const fn sites(&self) -> &HashMap<String, Vec<(String, Arc<SiteConfig>)>> {
        &self.sites
    }

    /// Returns a site.
    pub fn site(&self, url: &Url) -> &SiteConfig {
        self.get_site(url).unwrap_or(&self.default)
    }

    /// Returns concurrency.
    pub const fn concurrency(&self) -> &ConcurrencyConfig {
        &self.concurrency
    }

    /// Returns whether a cache is persistent.
    pub const fn persistent_cache(&self) -> bool {
        self.persistent_cache
    }

    /// Returns a rate limit.
    pub const fn rate_limit(&self) -> &RateLimitConfig {
        &self.rate_limit
    }

    /// Returns a canonical root directory of local files.
    pub fn root_directory(&self) -> Option<&Path> {
        self.root_directory.as_deref()
    }

    /// Sets concurrency.
    pub fn set_concurrency(mut self, concurrency: ConcurrencyConfig) -> Self {
        self.concurrency = concurrency;
        self
    }

    /// Sets ignored link patterns.
    pub fn set_ignored_links(mut self, links: Vec<Regex>) -> Self {
        self.ignored_links = links;
        self
    }

    /// Sets persistent cache.
    pub const fn set_persistent_cache(mut self, persistent_cache: bool) -> Self {
        self.persistent_cache = persistent_cache;
        self
    }

    /// Sets a rate limit.
    pub fn set_rate_limit(mut self, rate_limit: RateLimitConfig) -> Self {
        self.rate_limit = rate_limit;
        self
    }

    /// Sets a canonical root directory of local files.
    pub fn set_root_directory(mut self, directory: Option<PathBuf>) -> Self {
        self.root_directory = directory;
        self
    }

    pub(crate) fn get_site(&self, url: &Url) -> Option<&SiteConfig> {
        self.sites()
            .get(url.host_str().unwrap_or_default())?
            .iter()
            .find_map(|(path, config)| url.path().starts_with(path).then_some(config.as_ref()))
    }
}

/// A site configuration.
#[derive(Clone, Debug, Default)]
pub struct SiteConfig {
    id: Option<Arc<str>>,
    cache: CacheConfig,
    headers: HeaderMap,
    ignored_fragments: Vec<Regex>,
    max_redirects: usize,
    recursive: bool,
    retry: Arc<RetryConfig>,
    scheme: SchemeConfig,
    status: StatusConfig,
    timeout: Option<Duration>,
    validation: ValidationConfig,
}

impl SiteConfig {
    /// Creates a site configuration.
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns an ID.
    pub const fn id(&self) -> Option<&Arc<str>> {
        self.id.as_ref()
    }

    /// Returns a cache configuration.
    pub const fn cache(&self) -> &CacheConfig {
        &self.cache
    }

    /// Returns headers attached to HTTP requests.
    pub const fn headers(&self) -> &HeaderMap {
        &self.headers
    }

    /// Returns ignored fragment patterns.
    pub fn ignored_fragments(&self) -> &[Regex] {
        &self.ignored_fragments
    }

    /// Returns a retry configuration.
    pub const fn retry(&self) -> &Arc<RetryConfig> {
        &self.retry
    }

    /// Returns a status code configuration.
    pub const fn status(&self) -> &StatusConfig {
        &self.status
    }

    /// Returns a scheme configuration.
    pub const fn scheme(&self) -> &SchemeConfig {
        &self.scheme
    }

    /// Returns a maximum number of redirects.
    pub const fn max_redirects(&self) -> usize {
        self.max_redirects
    }

    /// Returns a timeout.
    pub const fn timeout(&self) -> Option<Duration> {
        self.timeout
    }

    /// Returns whether we should validate the website recursively.
    pub const fn recursive(&self) -> bool {
        self.recursive
    }

    /// Returns a validation configuration.
    pub const fn validation(&self) -> &ValidationConfig {
        &self.validation
    }

    /// Sets an ID.
    pub fn set_id(mut self, id: Option<Arc<str>>) -> Self {
        self.id = id;
        self
    }

    /// Sets a cache configuration.
    pub const fn set_cache(mut self, cache: CacheConfig) -> Self {
        self.cache = cache;
        self
    }

    /// Sets request headers.
    pub fn set_headers(mut self, headers: HeaderMap) -> Self {
        self.headers = headers;
        self
    }

    /// Sets ignored fragment patterns.
    pub fn set_ignored_fragments(mut self, fragments: Vec<Regex>) -> Self {
        self.ignored_fragments = fragments;
        self
    }

    /// Sets a retry configuration.
    pub fn set_retry(mut self, retry: Arc<RetryConfig>) -> Self {
        self.retry = retry;
        self
    }

    /// Sets a status code configuration.
    pub fn set_status(mut self, status: StatusConfig) -> Self {
        self.status = status;
        self
    }

    /// Sets a scheme configuration.
    pub fn set_scheme(mut self, scheme: SchemeConfig) -> Self {
        self.scheme = scheme;
        self
    }

    /// Sets a maximum number of redirects.
    pub const fn set_max_redirects(mut self, count: usize) -> Self {
        self.max_redirects = count;
        self
    }

    /// Sets a timeout.
    pub const fn set_timeout(mut self, duration: Option<Duration>) -> Self {
        self.timeout = duration;
        self
    }

    /// Sets whether we should validate the website recursively
    pub const fn set_recursive(mut self, recursive: bool) -> Self {
        self.recursive = recursive;
        self
    }

    /// Sets a validation configuration.
    pub fn set_validation(mut self, validation: ValidationConfig) -> Self {
        self.validation = validation;
        self
    }
}

impl PartialEq for SiteConfig {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
            && self.cache == other.cache
            && self.headers == other.headers
            && patterns_equal(&self.ignored_fragments, &other.ignored_fragments)
            && self.max_redirects == other.max_redirects
            && self.recursive == other.recursive
            && self.retry == other.retry
            && self.scheme == other.scheme
            && self.status == other.status
            && self.timeout == other.timeout
            && self.validation == other.validation
    }
}

fn patterns_equal(one: &[Regex], other: &[Regex]) -> bool {
    one.len() == other.len()
        && one
            .iter()
            .zip(other)
            .all(|(one, other)| one.as_str() == other.as_str())
}

/// A status code configuration.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StatusConfig {
    accepted: HashSet<StatusCode>,
}

impl StatusConfig {
    /// Creates a status code configuration.
    pub const fn new(accepted: HashSet<StatusCode>) -> Self {
        Self { accepted }
    }

    /// Returns whether a status code is accepted.
    pub fn accepted(&self, status: StatusCode) -> bool {
        self.accepted.contains(&status)
    }
}

impl Default for StatusConfig {
    fn default() -> Self {
        Self {
            accepted: DEFAULT_ACCEPTED_STATUS_CODES.iter().copied().collect(),
        }
    }
}

/// A scheme configuration.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SchemeConfig {
    accepted: HashSet<String>,
}

impl SchemeConfig {
    /// Creates a scheme configuration.
    pub const fn new(accepted: HashSet<String>) -> Self {
        Self { accepted }
    }

    /// Returns whether a scheme is accepted.
    pub fn accepted(&self, scheme: &str) -> bool {
        self.accepted.contains(scheme)
    }
}

impl Default for SchemeConfig {
    fn default() -> Self {
        Self {
            accepted: DEFAULT_ACCEPTED_SCHEMES
                .iter()
                .copied()
                .map(ToOwned::to_owned)
                .collect(),
        }
    }
}

/// A validation configuration.
#[derive(Clone, Debug, Eq, PartialEq, Default)]
pub struct ValidationConfig {
    html: Option<MarkupConfig>,
    svg: Option<MarkupConfig>,
}

impl ValidationConfig {
    /// Returns an HTML validation configuration.
    pub const fn html(&self) -> Option<&MarkupConfig> {
        self.html.as_ref()
    }

    /// Returns an SVG validation configuration.
    pub const fn svg(&self) -> Option<&MarkupConfig> {
        self.svg.as_ref()
    }

    /// Sets an HTML validation configuration.
    pub fn set_html(mut self, config: Option<MarkupConfig>) -> Self {
        self.html = config;
        self
    }

    /// Sets an SVG validation configuration.
    pub fn set_svg(mut self, config: Option<MarkupConfig>) -> Self {
        self.svg = config;
        self
    }
}

/// A markup validation configuration.
#[derive(Clone, Debug, Default)]
pub struct MarkupConfig {
    ignored_attributes: Vec<Regex>,
    ignored_elements: Vec<Regex>,
}

impl MarkupConfig {
    /// Creates a markup validation configuration.
    pub const fn new(ignored_attributes: Vec<Regex>, ignored_elements: Vec<Regex>) -> Self {
        Self {
            ignored_attributes,
            ignored_elements,
        }
    }

    /// Returns ignored attributes.
    pub fn ignored_attributes(&self) -> &[Regex] {
        &self.ignored_attributes
    }

    /// Returns ignored elements.
    pub fn ignored_elements(&self) -> &[Regex] {
        &self.ignored_elements
    }
}

impl PartialEq for MarkupConfig {
    fn eq(&self, other: &Self) -> bool {
        patterns_equal(&self.ignored_attributes, &other.ignored_attributes)
            && patterns_equal(&self.ignored_elements, &other.ignored_elements)
    }
}

impl Eq for MarkupConfig {}

/// A cache configuration.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct CacheConfig {
    max_age: Duration,
    stale_while_revalidate: Duration,
}

impl CacheConfig {
    /// Creates a cache configuration.
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns a maximum age.
    pub const fn max_age(&self) -> Duration {
        self.max_age
    }

    /// Returns a stale-while-revalidate period.
    pub const fn stale_while_revalidate(&self) -> Duration {
        self.stale_while_revalidate
    }

    /// Sets a maximum age.
    pub const fn set_max_age(mut self, age: Duration) -> Self {
        self.max_age = age;
        self
    }

    /// Sets a stale-while-revalidate period.
    pub const fn set_stale_while_revalidate(mut self, period: Duration) -> Self {
        self.stale_while_revalidate = period;
        self
    }
}

/// A retry configuration.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RetryConfig {
    count: usize,
    factor: f64,
    interval: RetryDurationConfig,
    statuses: HashSet<StatusCode>,
}

impl RetryConfig {
    /// Creates a configuration.
    pub fn new() -> Self {
        Self {
            count: 0,
            factor: 1.0,
            interval: Default::default(),
            statuses: Default::default(),
        }
    }

    /// Returns a count.
    pub const fn count(&self) -> usize {
        self.count
    }

    /// Returns a factor.
    pub const fn factor(&self) -> f64 {
        self.factor
    }

    /// Returns a duration configuration.
    pub const fn interval(&self) -> &RetryDurationConfig {
        &self.interval
    }

    /// Returns a set of status codes.
    pub const fn statuses(&self) -> &HashSet<StatusCode> {
        &self.statuses
    }

    /// Sets a count.
    pub const fn set_count(mut self, count: usize) -> Self {
        self.count = count;
        self
    }

    /// Sets a factor.
    pub const fn set_factor(mut self, factor: f64) -> Self {
        self.factor = factor;
        self
    }

    /// Sets a duration configuration.
    pub const fn set_interval(mut self, duration: RetryDurationConfig) -> Self {
        self.interval = duration;
        self
    }

    /// Sets a set of status codes.
    pub fn set_statuses(mut self, statuses: HashSet<StatusCode>) -> Self {
        self.statuses = statuses;
        self
    }
}

/// A retry duration configuration.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct RetryDurationConfig {
    initial: Duration,
    cap: Option<Duration>,
}

impl RetryDurationConfig {
    /// Creates a configuration.
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns an initial duration.
    pub const fn initial(&self) -> Duration {
        self.initial
    }

    /// Returns a cap duration.
    pub const fn cap(&self) -> Option<Duration> {
        self.cap
    }

    /// Sets an initial duration.
    pub const fn set_initial(mut self, duration: Duration) -> Self {
        self.initial = duration;
        self
    }

    /// Sets a cap duration.
    pub const fn set_cap(mut self, duration: Option<Duration>) -> Self {
        self.cap = duration;
        self
    }
}

/// A concurrency configuration.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ConcurrencyConfig {
    global: Option<usize>,
    sites: HashMap<String, usize>,
}

impl ConcurrencyConfig {
    /// Creates a configuration.
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns a global concurrency.
    pub const fn global(&self) -> Option<usize> {
        self.global
    }

    /// Returns concurrency per site.
    pub const fn sites(&self) -> &HashMap<String, usize> {
        &self.sites
    }

    /// Sets a global concurrency.
    pub const fn set_global(mut self, concurrency: Option<usize>) -> Self {
        self.global = concurrency;
        self
    }

    /// Sets concurrency per site.
    pub fn set_sites(mut self, sites: HashMap<String, usize>) -> Self {
        self.sites = sites;
        self
    }
}

/// A rate limit configuration.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct RateLimitConfig {
    global: Option<SiteRateLimitConfig>,
    sites: HashMap<String, SiteRateLimitConfig>,
}

impl RateLimitConfig {
    /// Creates a configuration.
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns a global rate limit.
    pub const fn global(&self) -> Option<&SiteRateLimitConfig> {
        self.global.as_ref()
    }

    /// Returns rate limits per site.
    pub const fn sites(&self) -> &HashMap<String, SiteRateLimitConfig> {
        &self.sites
    }

    /// Sets a global rate limit.
    pub const fn set_global(mut self, rate_limit: Option<SiteRateLimitConfig>) -> Self {
        self.global = rate_limit;
        self
    }

    /// Sets rate limits per site.
    pub fn set_sites(mut self, sites: HashMap<String, SiteRateLimitConfig>) -> Self {
        self.sites = sites;
        self
    }
}

/// A site rate limit configuration.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct SiteRateLimitConfig {
    supply: u64,
    window: Duration,
}

impl SiteRateLimitConfig {
    /// Creates a configuration.
    pub const fn new(supply: u64, window: Duration) -> Self {
        Self { supply, window }
    }

    /// Returns a supply.
    pub const fn supply(&self) -> u64 {
        self.supply
    }

    /// Returns a window.
    pub const fn window(&self) -> Duration {
        self.window
    }

    /// Sets a supply.
    pub const fn set_supply(mut self, supply: u64) -> Self {
        self.supply = supply;
        self
    }

    /// Sets a window.
    pub const fn set_window(mut self, window: Duration) -> Self {
        self.window = window;
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn site_config_path_order() {
        let config = Config::new(
            vec![],
            Default::default(),
            [(
                "example.com".to_string(),
                [
                    (
                        "/foo".to_string(),
                        SiteConfig::default()
                            .set_id(Some("foo".into()))
                            .set_recursive(true)
                            .into(),
                    ),
                    (
                        "/bar".to_string(),
                        SiteConfig::default()
                            .set_id(Some("bar".into()))
                            .set_recursive(true)
                            .into(),
                    ),
                    (
                        "/".to_string(),
                        SiteConfig::default()
                            .set_id(Some("top".into()))
                            .set_recursive(false)
                            .into(),
                    ),
                    (
                        "/baz".to_string(),
                        SiteConfig::default()
                            .set_id(Some("baz".into()))
                            .set_recursive(true)
                            .into(),
                    ),
                    (
                        "/qux".to_string(),
                        SiteConfig::default()
                            .set_id(Some("qux".into()))
                            .set_recursive(true)
                            .into(),
                    ),
                ]
                .into_iter()
                .collect(),
            )]
            .into(),
        );

        assert!(
            config
                .site(&Url::parse("http://example.com/foo").unwrap())
                .recursive()
        );
        assert!(
            config
                .site(&Url::parse("http://example.com/bar").unwrap())
                .recursive()
        );
        assert!(
            config
                .site(&Url::parse("http://example.com/baz").unwrap())
                .recursive()
        );
        assert!(
            config
                .site(&Url::parse("http://example.com/qux").unwrap())
                .recursive()
        );
        assert!(
            !config
                .site(&Url::parse("http://example.com/other").unwrap())
                .recursive()
        );
    }

    #[test]
    fn site_config_without_host() {
        let config = Config::new(
            vec![],
            Default::default(),
            [(
                "".to_string(),
                [(
                    "/foo".to_string(),
                    SiteConfig::default().set_recursive(true).into(),
                )]
                .into(),
            )]
            .into(),
        );

        assert!(
            config
                .site(&Url::parse("file:///foo/bar.md").unwrap())
                .recursive()
        );
        assert!(
            !config
                .site(&Url::parse("file:///bar/foo.md").unwrap())
                .recursive()
        );
        assert!(
            !config
                .site(&Url::parse("http://example.com/foo").unwrap())
                .recursive()
        );
    }

    #[test]
    fn compare_site_configs_with_ignored_fragments() {
        let config = SiteConfig::default().set_ignored_fragments(vec![Regex::new("foo").unwrap()]);

        assert_eq!(
            config,
            SiteConfig::default().set_ignored_fragments(vec![Regex::new("foo").unwrap()])
        );
        assert_ne!(config, SiteConfig::default());
        assert_ne!(
            config,
            SiteConfig::default().set_ignored_fragments(vec![Regex::new("bar").unwrap()])
        );
    }

    #[test]
    fn default_validation_config() {
        let config = ValidationConfig::default();

        assert!(config.html().is_none());
        assert!(config.svg().is_none());
    }

    #[test]
    fn set_validation_config_enabled() {
        let config = ValidationConfig::default()
            .set_html(Some(MarkupConfig::default()))
            .set_svg(Some(MarkupConfig::default()));

        assert!(config.html().is_some());
        assert!(config.svg().is_some());
    }

    #[test]
    fn validate_site_config() {
        let config = SiteConfig::default();

        assert!(config.validation().html().is_none());
        assert!(
            config
                .set_validation(ValidationConfig::default().set_html(Some(MarkupConfig::default())))
                .validation()
                .html()
                .is_some()
        );
    }

    #[test]
    fn retry_config_statuses() {
        let config = RetryConfig::new().set_statuses(HashSet::from([StatusCode::REQUEST_TIMEOUT]));

        assert_eq!(
            config.statuses(),
            &HashSet::from([StatusCode::REQUEST_TIMEOUT])
        );
    }

    mod parse_root {
        use super::*;
        use pretty_assertions::assert_eq;
        use tempfile::tempdir;
        #[cfg(unix)]
        use tokio::fs::symlink;
        use tokio::fs::{create_dir_all, write};

        #[tokio::test]
        async fn parse_url() {
            assert_eq!(
                parse_root("https://foo.com", Path::new("/bar"))
                    .await
                    .unwrap()
                    .as_str(),
                "https://foo.com/"
            );
        }

        #[tokio::test]
        async fn parse_file_url() {
            assert_eq!(
                parse_root("file:///foo.md", Path::new("/bar"))
                    .await
                    .unwrap()
                    .as_str(),
                "file:///foo.md"
            );
        }

        #[tokio::test]
        async fn parse_relative_path() {
            assert_eq!(
                parse_root("foo.md", Path::new("/bar"))
                    .await
                    .unwrap()
                    .as_str(),
                "file:///bar/foo.md"
            );
        }

        #[tokio::test]
        async fn parse_relative_path_in_directory() {
            assert_eq!(
                parse_root("foo/bar.md", Path::new("/baz"))
                    .await
                    .unwrap()
                    .as_str(),
                "file:///baz/foo/bar.md"
            );
        }

        #[tokio::test]
        async fn parse_relative_path_with_current_directory() {
            assert_eq!(
                parse_root("./foo.md", Path::new("/bar"))
                    .await
                    .unwrap()
                    .as_str(),
                "file:///bar/foo.md"
            );
        }

        #[tokio::test]
        async fn parse_relative_path_with_parent_directory() {
            assert_eq!(
                parse_root("../foo.md", Path::new("/bar/baz"))
                    .await
                    .unwrap()
                    .as_str(),
                "file:///bar/foo.md"
            );
        }

        #[tokio::test]
        async fn parse_absolute_path() {
            assert_eq!(
                parse_root("/foo.md", Path::new("/bar"))
                    .await
                    .unwrap()
                    .as_str(),
                "file:///foo.md"
            );
        }

        #[tokio::test]
        async fn parse_path_with_special_characters() {
            assert_eq!(
                parse_root("foo bar#baz?%.md", Path::new("/bar"))
                    .await
                    .unwrap()
                    .as_str(),
                "file:///bar/foo%20bar%23baz%3F%25.md"
            );
        }

        #[tokio::test]
        async fn parse_relative_directory_path() {
            assert_eq!(
                parse_root("foo/", Path::new("/bar"))
                    .await
                    .unwrap()
                    .as_str(),
                "file:///bar/foo/"
            );
        }

        #[tokio::test]
        async fn parse_relative_directory_path_in_directory() {
            assert_eq!(
                parse_root("foo/bar/", Path::new("/baz"))
                    .await
                    .unwrap()
                    .as_str(),
                "file:///baz/foo/bar/"
            );
        }

        #[tokio::test]
        async fn parse_relative_directory_path_with_current_directory() {
            assert_eq!(
                parse_root("./", Path::new("/bar")).await.unwrap().as_str(),
                "file:///bar/"
            );
        }

        #[tokio::test]
        async fn parse_relative_directory_path_with_parent_directory() {
            assert_eq!(
                parse_root("../foo/", Path::new("/bar/baz"))
                    .await
                    .unwrap()
                    .as_str(),
                "file:///bar/foo/"
            );
        }

        #[tokio::test]
        async fn parse_absolute_directory_path() {
            assert_eq!(
                parse_root("/foo/", Path::new("/bar"))
                    .await
                    .unwrap()
                    .as_str(),
                "file:///foo/"
            );
        }

        #[tokio::test]
        async fn parse_directory_path_with_special_characters() {
            assert_eq!(
                parse_root("foo bar#baz?%/", Path::new("/bar"))
                    .await
                    .unwrap()
                    .as_str(),
                "file:///bar/foo%20bar%23baz%3F%25/"
            );
        }

        #[cfg(unix)]
        #[tokio::test]
        async fn resolve_symbolic_link() {
            let directory = tempdir().unwrap();
            let directory = canonicalize(directory.path()).await.unwrap();

            create_dir_all(directory.join("foo")).await.unwrap();
            write(directory.join("foo/bar.md"), "").await.unwrap();
            symlink("foo", directory.join("baz")).await.unwrap();

            assert_eq!(
                parse_root("baz/bar.md", &directory).await.unwrap(),
                Url::from_file_path(directory.join("foo/bar.md")).unwrap()
            );
        }

        #[cfg(unix)]
        #[tokio::test]
        async fn resolve_symbolic_link_to_directory() {
            let directory = tempdir().unwrap();
            let directory = canonicalize(directory.path()).await.unwrap();

            create_dir_all(directory.join("foo")).await.unwrap();
            symlink("foo", directory.join("bar")).await.unwrap();

            assert_eq!(
                parse_root("bar/", &directory).await.unwrap(),
                Url::from_directory_path(directory.join("foo")).unwrap()
            );
        }

        #[cfg(unix)]
        #[tokio::test]
        async fn resolve_symbolic_link_in_file_url() {
            let directory = tempdir().unwrap();
            let directory = canonicalize(directory.path()).await.unwrap();

            create_dir_all(directory.join("foo")).await.unwrap();
            write(directory.join("foo/bar.md"), "").await.unwrap();
            symlink("foo", directory.join("baz")).await.unwrap();

            assert_eq!(
                parse_root(
                    &format!(
                        "{}#qux",
                        Url::from_file_path(directory.join("baz/bar.md")).unwrap()
                    ),
                    Path::new("/"),
                )
                .await
                .unwrap()
                .as_str(),
                format!(
                    "{}#qux",
                    Url::from_file_path(directory.join("foo/bar.md")).unwrap()
                )
            );
        }

        #[cfg(unix)]
        #[tokio::test]
        async fn resolve_symbolic_link_to_directory_in_file_url() {
            let directory = tempdir().unwrap();
            let directory = canonicalize(directory.path()).await.unwrap();

            create_dir_all(directory.join("foo")).await.unwrap();
            symlink("foo", directory.join("bar")).await.unwrap();

            assert_eq!(
                parse_root(
                    Url::from_directory_path(directory.join("bar"))
                        .unwrap()
                        .as_str(),
                    Path::new("/"),
                )
                .await
                .unwrap(),
                Url::from_directory_path(directory.join("foo")).unwrap()
            );
        }

        #[tokio::test]
        async fn parse_relative_path_in_relative_directory() {
            assert_eq!(
                parse_root("foo.md", Path::new("bar")).await,
                Err(ParseError::RelativeUrlWithoutBase)
            );
        }

        #[tokio::test]
        async fn parse_invalid_url() {
            assert_eq!(
                parse_root("https://", Path::new("/bar")).await,
                Err(ParseError::EmptyHost)
            );
        }
    }
}

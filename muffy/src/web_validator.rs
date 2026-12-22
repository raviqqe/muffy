mod context;

use self::context::Context;
use crate::{
    config::{Config, SiteConfig},
    document_output::DocumentOutput,
    document_parser::DocumentParser,
    document_type::DocumentType,
    element::Element,
    element_output::ElementOutput,
    error::{Error, ItemError},
    file_system::{FileSystem, FileType},
    http_client::{HttpClient, ROBOTS_PATH},
    item_output::ItemOutput,
    markdown,
    request::Request,
    response::Response,
    robot_list::RobotList,
    sitemap,
};
use alloc::sync::Arc;
use core::{iter, str, time::Duration};
use data_url::DataUrl;
use futures::{Stream, StreamExt, future::try_join_all};
use http::{
    HeaderValue, StatusCode,
    header::{CONTENT_TYPE, HeaderMap},
};
use itertools::Itertools;
use muffy_document::document::{self, Node};
use muffy_validation::MarkupError;
use percent_encoding::percent_decode_str;
use std::{
    collections::HashMap,
    path::{Component, Path, PathBuf},
};
use tokio::{spawn, sync::mpsc::channel, task::JoinHandle};
use tokio_stream::wrappers::ReceiverStream;
use url::{ParseError, Url};

type ElementFuture = (Element, Vec<JoinHandle<Result<ItemOutput, ItemError>>>);

const JOB_CAPACITY: usize = 1 << 16;
const JOB_COMPLETION_BUFFER: usize = 1 << 8;

pub(crate) const FILE_SCHEME: &str = "file";
const DATA_SCHEME: &str = "data";
const DOCUMENT_SCHEMES: &[&str] = &[FILE_SCHEME, "http", "https"];
const SVG_MEDIA_TYPE: &str = "image/svg+xml";
const FILE_MEDIA_TYPES: &[(&[&str], &str)] = &[
    (&["css"], "text/css"),
    (&["htm", "html"], "text/html"),
    (markdown::EXTENSIONS, markdown::MEDIA_TYPE),
    (&["svg"], SVG_MEDIA_TYPE),
];
const PSEUDO_DOCUMENT_ELEMENT: &str = "#document";
const FRAGMENT_ATTRIBUTES: &[&str] = &["id", "name", "xml:id"];
const HREF_ATTRIBUTES: &[&str] = &["href", "xlink:href"];
const SVG_NAMESPACE: &str = "http://www.w3.org/2000/svg";
const SVG_ROOT_ELEMENT: &str = "svg";
const META_LINK_PROPERTIES: &[&str] = &[
    "og:image",
    "og:audio",
    "og:video",
    "og:image:url",
    "og:image:secure_url",
    "twitter:image",
];
const LINK_ORIGIN_RELATIONS: &[&str] = &["dns-prefetch", "preconnect"];

/// A web validator.
pub struct WebValidator(Arc<WebValidatorInner>);

struct WebValidatorInner {
    http_client: HttpClient,
    file_system: Box<dyn FileSystem>,
    document_parser: DocumentParser,
}

impl WebValidator {
    /// Creates a web validator.
    pub fn new(
        http_client: HttpClient,
        file_system: impl FileSystem + 'static,
        document_parser: DocumentParser,
    ) -> Self {
        Self(
            WebValidatorInner {
                http_client,
                file_system: Box::new(file_system),
                document_parser,
            }
            .into(),
        )
    }

    fn cloned(&self) -> Self {
        Self(self.0.clone())
    }

    /// Validates websites and local files recursively.
    pub async fn validate(
        &self,
        config: &Config,
    ) -> Result<impl Stream<Item = Result<DocumentOutput, Error>> + use<>, Error> {
        let (sender, receiver) = channel(JOB_CAPACITY);
        let context = Arc::new(Context::new(sender, config.clone()));

        try_join_all(
            config
                .roots()
                .map(|url| self.cloned().validate_root(context.clone(), url.clone())),
        )
        .await?;

        Ok(ReceiverStream::new(receiver)
            .map(Box::into_pin)
            .buffer_unordered(JOB_COMPLETION_BUFFER))
    }

    async fn validate_root(self, context: Arc<Context>, url: Url) -> Result<ItemOutput, ItemError> {
        if url.scheme() == FILE_SCHEME {
            self.validate_file_link(context, url, None).await
        } else {
            self.validate_link(context, url.into(), None).await
        }
    }

    async fn validate_link(
        self,
        context: Arc<Context>,
        url: String,
        document_type: Option<DocumentType>,
    ) -> Result<ItemOutput, ItemError> {
        let url = Url::parse(&url)?;

        if context
            .config()
            .ignored_links()
            .any(|pattern| pattern.is_match(url.as_str()))
        {
            return Ok(ItemOutput::new());
        } else if document_type != Some(DocumentType::Robots) {
            let _ = Box::into_pin(Box::new(self.cloned().validate_link(
                context.clone(),
                url.join(ROBOTS_PATH)?.into(),
                Some(DocumentType::Robots),
            )))
            .await;
        }

        let mut document_url = url.clone();
        // We keep this fragment removal not configurable as otherwise we might have a
        // lot more requests for the same HTML pages, which makes crawling
        // unacceptably inefficient.
        document_url.set_fragment(None);

        let site = context.config().site(&url);
        let Some(response) = self
            .0
            .http_client
            .get(
                &Request::new(document_url, site.headers().clone())
                    .set_max_age(site.cache().max_age())
                    .set_max_redirects(site.max_redirects())
                    .set_retry(site.retry().clone())
                    .set_site_id(site.id().cloned())
                    .set_stale_while_revalidate(site.cache().stale_while_revalidate())
                    .set_timeout(site.timeout()),
            )
            .await?
        else {
            return Ok(ItemOutput::default());
        };

        if !context
            .config()
            .site(&url)
            .status()
            .accepted(response.status())
        {
            return Err(ItemError::HttpStatus(response.status()));
        }

        let Some(document_type) = Self::validate_document_type(&response, document_type)? else {
            return Ok(ItemOutput::new().with_response(response));
        };

        if let Some(fragment) = url.fragment()
            && matches!(document_type, DocumentType::Html | DocumentType::Svg)
            && !site
                .ignored_fragments()
                .iter()
                .any(|pattern| pattern.is_match(fragment))
            && !self.has_element(&response, fragment).await?
        {
            return Err(ItemError::ElementNotFound(fragment.into()));
        }

        if context
            .config()
            .get_site(&url)
            .is_some_and(SiteConfig::recursive)
            && context
                .config()
                .get_site(response.url())
                .is_none_or(SiteConfig::recursive)
            && context.insert_document(response.url().to_string()).await
        {
            let handle = spawn({
                let context = context.clone();
                let response = response.clone();

                async move {
                    let site = Arc::new(response.url().clone());

                    self.validate_document(context, response, site, document_type)
                        .await
                }
            });

            context
                .job_sender()
                .send(Box::new(async move { handle.await? }))
                .await
                .unwrap();
        }

        Ok(ItemOutput::new().with_response(response))
    }

    async fn validate_document(
        &self,
        context: Arc<Context>,
        response: Arc<Response>,
        site: Arc<Url>,
        document_type: DocumentType,
    ) -> Result<DocumentOutput, Error> {
        let futures = match document_type {
            DocumentType::Css => self.validate_css(&context, &response, &site),
            DocumentType::Html => self.validate_html(&context, &response, &site).await?,
            DocumentType::Markdown => self.validate_markdown(&context, &response).await?,
            DocumentType::Robots => self.validate_robots(&context, &response)?,
            DocumentType::Sitemap => self.validate_sitemap(&context, &response),
            DocumentType::Svg => self.validate_svg(&context, &response, &site).await?,
        };
        let (elements, futures) = futures.into_iter().unzip::<_, _, Vec<_>, Vec<_>>();

        Ok(DocumentOutput::new(
            response.url().clone(),
            elements
                .into_iter()
                .zip(try_join_all(futures.into_iter().map(try_join_all)).await?)
                .map(|(element, results)| ElementOutput::new(element, results))
                .collect(),
        ))
    }

    async fn validate_element_link(
        self,
        context: Arc<Context>,
        url: String,
        base: Arc<Url>,
        site: Arc<Url>,
        document_type: Option<DocumentType>,
    ) -> Result<ItemOutput, ItemError> {
        if site.scheme() == FILE_SCHEME
            && base.scheme() == FILE_SCHEME
            && Url::parse(&url) == Err(ParseError::RelativeUrlWithoutBase)
        {
            return self
                .validate_file_link(
                    context.clone(),
                    Self::resolve_local_link(&context, &url, &base)?,
                    document_type,
                )
                .await;
        }

        let url = base.join(&url)?;

        if url.scheme() == DATA_SCHEME {
            self.validate_data_link(context, url, site).await
        } else if !DOCUMENT_SCHEMES.contains(&url.scheme()) {
            Ok(ItemOutput::new())
        } else if url.scheme() != FILE_SCHEME
            && context.config().site(&url).scheme().accepted(url.scheme())
        {
            self.validate_link(context, url.to_string(), document_type)
                .await
        } else if context
            .config()
            .ignored_links()
            .any(|pattern| pattern.is_match(url.as_str()))
        {
            Ok(ItemOutput::new())
        } else {
            Err(ItemError::InvalidScheme(url.scheme().into()))
        }
    }

    async fn validate_data_link(
        self,
        context: Arc<Context>,
        url: Url,
        site: Arc<Url>,
    ) -> Result<ItemOutput, ItemError> {
        if context
            .config()
            .ignored_links()
            .any(|pattern| pattern.is_match(url.as_str()))
        {
            return Ok(ItemOutput::new());
        }

        let data_url = DataUrl::process(url.as_str())?;

        if !data_url.mime_type().matches("image", "svg+xml") {
            return Ok(ItemOutput::new());
        }

        let mut document_url = url.clone();
        document_url.set_fragment(None);

        let response = Arc::new(Response::new(
            document_url,
            StatusCode::OK,
            HeaderMap::from_iter([(CONTENT_TYPE, HeaderValue::from_static(SVG_MEDIA_TYPE))]),
            data_url.decode_to_vec()?.0,
            Duration::default(),
        ));

        if let Some(fragment) = url.fragment()
            && !context
                .config()
                .site(&site)
                .ignored_fragments()
                .iter()
                .any(|pattern| pattern.is_match(fragment))
            && !self.has_element(&response, fragment).await?
        {
            return Err(ItemError::ElementNotFound(fragment.into()));
        }

        if context.insert_document(response.url().to_string()).await {
            let handle = spawn({
                let context = context.clone();
                let response = response.clone();

                async move {
                    self.validate_document(context, response, site, DocumentType::Svg)
                        .await
                }
            });

            context
                .job_sender()
                .send(Box::new(async move { handle.await? }))
                .await
                .unwrap();
        }

        Ok(ItemOutput::new())
    }

    async fn validate_file_link(
        self,
        context: Arc<Context>,
        url: Url,
        document_type: Option<DocumentType>,
    ) -> Result<ItemOutput, ItemError> {
        if context
            .config()
            .ignored_links()
            .any(|pattern| pattern.is_match(url.as_str()))
        {
            return Ok(ItemOutput::new());
        }

        let path = Self::convert_file_url(&url)?;

        if let Some(directory) = context.config().root_directory()
            && !self.is_in_root_directory(&path, directory).await?
        {
            return Err(ItemError::FileOutsideRootDirectory(path));
        }

        let Some(file_type) = self.0.file_system.file_type(&path).await? else {
            return Err(ItemError::FileNotFound(path));
        };

        if file_type == FileType::Directory
            && let Some(path) = self.find_readme(&path).await?
        {
            let mut url = url;
            url.set_path(Self::convert_file_path(&path)?.path());

            return Box::into_pin(Box::new(self.validate_file_link(
                context,
                url,
                document_type,
            )))
            .await;
        }

        if file_type != FileType::File {
            return Ok(ItemOutput::new());
        }

        // We identify documents and their types by their canonical paths as
        // symbolic links can give a file many paths. Links in documents also
        // resolve against those paths.
        let Some(canonical_path) = self.0.file_system.canonicalize(&path).await? else {
            return Err(ItemError::FileNotFound(path));
        };
        let Some(&(_, media_type)) = canonical_path.extension().and_then(|extension| {
            FILE_MEDIA_TYPES.iter().find(|(extensions, _)| {
                extensions
                    .iter()
                    .any(|other| extension.eq_ignore_ascii_case(other))
            })
        }) else {
            return Ok(ItemOutput::new());
        };
        let response = Arc::new(Response::new(
            Self::convert_file_path(&canonical_path)?,
            StatusCode::OK,
            HeaderMap::from_iter([(CONTENT_TYPE, HeaderValue::from_static(media_type))]),
            self.0.file_system.read(&canonical_path).await?,
            Duration::default(),
        ));
        let Some(document_type) = Self::validate_document_type(&response, document_type)? else {
            return Ok(ItemOutput::new());
        };

        if let Some(fragment) = url.fragment()
            && matches!(
                document_type,
                DocumentType::Html | DocumentType::Markdown | DocumentType::Svg
            )
            && !context
                .config()
                .site(response.url())
                .ignored_fragments()
                .iter()
                .any(|pattern| pattern.is_match(fragment))
        {
            let fragment = percent_decode_str(fragment).decode_utf8_lossy();

            if !self
                .has_fragment(&response, document_type, &fragment)
                .await?
            {
                return Err(ItemError::ElementNotFound(fragment.into()));
            }
        }

        if context.insert_document(response.url().to_string()).await {
            let handle = spawn({
                let context = context.clone();
                let response = response.clone();

                async move {
                    let site = Arc::new(response.url().clone());

                    self.validate_document(context, response, site, document_type)
                        .await
                }
            });

            context
                .job_sender()
                .send(Box::new(async move { handle.await? }))
                .await
                .unwrap();
        }

        Ok(ItemOutput::new())
    }

    fn validate_css(
        &self,
        context: &Arc<Context>,
        response: &Arc<Response>,
        site: &Arc<Url>,
    ) -> Vec<ElementFuture> {
        match muffy_css::parse(response.body()) {
            Ok((entries, errors)) => {
                let base = Arc::new(response.url().clone());

                errors
                    .into_iter()
                    .map(|error| {
                        (
                            Element::new(PSEUDO_DOCUMENT_ELEMENT.into(), vec![]),
                            vec![spawn(async move { Err(ItemError::CssSyntax(error)) })],
                        )
                    })
                    .chain(entries.into_iter().map(|entry| {
                        let (name, url, document_type) = match entry {
                            muffy_css::Entry::Import(url) => {
                                ("@import", url, Some(DocumentType::Css))
                            }
                            muffy_css::Entry::Url(url) => ("url", url, None),
                        };

                        (
                            Element::new(name.into(), vec![("url".into(), url.clone())]),
                            vec![spawn(self.cloned().validate_element_link(
                                context.clone(),
                                url,
                                base.clone(),
                                site.clone(),
                                document_type,
                            ))],
                        )
                    }))
                    .collect()
            }
            Err(error) => vec![(
                Element::new(PSEUDO_DOCUMENT_ELEMENT.into(), vec![]),
                vec![spawn(async move { Err(ItemError::Css(error)) })],
            )],
        }
    }

    async fn validate_html(
        &self,
        context: &Arc<Context>,
        response: &Arc<Response>,
        site: &Arc<Url>,
    ) -> Result<Vec<ElementFuture>, Error> {
        let mut futures = vec![];
        let document = self.0.document_parser.parse(response).await?;
        let base = document
            .base()
            .filter(|href| !Self::is_file_base(site, href))
            .map(|href| {
                if site.scheme() == FILE_SCHEME {
                    Self::resolve_local_link(context, href, response.url())
                } else {
                    Ok(response.url().join(href)?)
                }
            })
            .transpose()?
            .unwrap_or_else(|| response.url().clone())
            .into();

        for node in document.children() {
            self.validate_html_element(context, &base, site, node, &mut futures)?;
        }

        Ok(futures)
    }

    fn validate_html_element(
        &self,
        context: &Arc<Context>,
        base: &Arc<Url>,
        site: &Arc<Url>,
        node: &Node,
        futures: &mut Vec<ElementFuture>,
    ) -> Result<(), Error> {
        if let Node::Element(element) = &node {
            if let Some(future) = self.validate_html_element_content(context, base, site, element) {
                futures.push(future);
            }

            for node in element.children() {
                self.validate_html_element(context, base, site, node, futures)?;
            }
        }

        Ok(())
    }

    fn validate_html_element_content(
        &self,
        context: &Arc<Context>,
        base: &Arc<Url>,
        site: &Arc<Url>,
        element: &document::Element,
    ) -> Option<ElementFuture> {
        let attributes = HashMap::<_, _>::from_iter(element.attributes());
        let mut links = vec![];

        match element.name() {
            "base" => {
                // We report a base URL with the file scheme once here instead
                // of on every link as we ignore it when resolving links.
                if let Some(value) = attributes.get("href")
                    && Self::is_file_base(site, value)
                {
                    links.push((vec![("href", value)], vec![(value.to_string(), None)]));
                }
            }
            "link" => {
                if !attributes
                    .get("rel")
                    .map(|rel| LINK_ORIGIN_RELATIONS.contains(rel))
                    .unwrap_or_default()
                    && let Some(value) = attributes.get("href")
                {
                    links.push((
                        vec![("href", value)],
                        vec![(
                            value.to_string(),
                            match attributes.get("rel").copied() {
                                Some("sitemap") => Some(DocumentType::Sitemap),
                                Some("stylesheet") => Some(DocumentType::Css),
                                _ => None,
                            },
                        )],
                    ));
                }
            }
            "meta" => {
                if let Some(content) = attributes.get("content")
                    && let Some(property) = attributes.get("property")
                    && META_LINK_PROPERTIES.contains(property)
                {
                    links.push((
                        vec![("property", property), ("content", content)],
                        vec![(content.to_string(), None)],
                    ));
                }
            }
            _ => links.extend(
                Self::collect_links(&attributes)
                    .into_iter()
                    .map(|(name, links)| {
                        (
                            vec![(name, &attributes[name])],
                            links.into_iter().map(|link| (link, None)).collect(),
                        )
                    }),
            ),
        }

        let validation_result =
            if let Some(config) = context.config().site(site).validation().html() {
                muffy_validation::validate_html_element(
                    element,
                    config.ignored_attributes(),
                    config.ignored_elements(),
                )
            } else {
                Ok(())
            };

        let mut items = links
            .iter()
            .flat_map(|(_, links)| {
                links.iter().map(|(link, document_type)| {
                    spawn(self.cloned().validate_element_link(
                        context.clone(),
                        link.to_string(),
                        base.clone(),
                        site.clone(),
                        *document_type,
                    ))
                })
            })
            .collect::<Vec<_>>();

        if let Err(error) = &validation_result {
            items.extend(Self::spawn_markup_errors(error));
        }

        if items.is_empty() {
            None
        } else {
            Some((
                Self::create_output_element(
                    element,
                    &attributes,
                    links
                        .iter()
                        .flat_map(|(attributes, _)| attributes.iter().map(|(name, _)| *name)),
                    &validation_result,
                ),
                items,
            ))
        }
    }

    async fn validate_markdown(
        &self,
        context: &Arc<Context>,
        response: &Arc<Response>,
    ) -> Result<Vec<ElementFuture>, Error> {
        let mut futures = vec![];
        let base = Arc::new(response.url().clone());

        for node in self.0.document_parser.parse(response).await?.children() {
            self.validate_markdown_element(context, &base, node, &mut futures);
        }

        Ok(futures)
    }

    fn validate_markdown_element(
        &self,
        context: &Arc<Context>,
        base: &Arc<Url>,
        node: &Node,
        futures: &mut Vec<ElementFuture>,
    ) {
        let Node::Element(element) = node else { return };

        let attributes = HashMap::from_iter(element.attributes());
        let links = Self::collect_links(&attributes);

        if !links.is_empty() {
            futures.push((
                Self::create_output_element(
                    element,
                    &attributes,
                    links.iter().map(|(name, _)| *name),
                    &Ok(()),
                ),
                links
                    .into_iter()
                    .flat_map(|(_, links)| links)
                    .map(|link| {
                        spawn(self.cloned().validate_element_link(
                            context.clone(),
                            link,
                            base.clone(),
                            base.clone(),
                            None,
                        ))
                    })
                    .collect(),
            ));
        }

        for node in element.children() {
            self.validate_markdown_element(context, base, node, futures);
        }
    }

    fn validate_robots(
        &self,
        context: &Arc<Context>,
        response: &Arc<Response>,
    ) -> Result<Vec<ElementFuture>, Error> {
        Ok(RobotList::parse(str::from_utf8(response.body())?)
            .sitemaps()
            .map(|url| {
                (
                    Element::new("sitemap".into(), vec![]),
                    vec![spawn(self.cloned().validate_link(
                        context.clone(),
                        url.to_owned(),
                        Some(DocumentType::Sitemap),
                    ))],
                )
            })
            .collect::<Vec<_>>())
    }

    fn validate_sitemap(
        &self,
        context: &Arc<Context>,
        response: &Arc<Response>,
    ) -> Vec<ElementFuture> {
        match sitemap::parse(response.body()) {
            Ok(entries) => entries
                .into_iter()
                .map(|entry| {
                    let (url, document_type) = match entry {
                        sitemap::Entry::Sitemap(url) => (url, Some(DocumentType::Sitemap)),
                        sitemap::Entry::Url(url) => (url, None),
                    };

                    (
                        Element::new("loc".into(), vec![]),
                        vec![spawn(self.cloned().validate_link(
                            context.clone(),
                            url,
                            document_type,
                        ))],
                    )
                })
                .collect(),
            Err(error) => vec![(
                Element::new("sitemap".into(), vec![]),
                vec![spawn(async move { Err(ItemError::Sitemap(error)) })],
            )],
        }
    }

    async fn validate_svg(
        &self,
        context: &Arc<Context>,
        response: &Arc<Response>,
        site: &Arc<Url>,
    ) -> Result<Vec<ElementFuture>, Error> {
        let mut futures = vec![];
        let base = Arc::new(response.url().clone());
        let document = self.0.document_parser.parse(response).await?;

        for error in document.errors().unique().sorted() {
            let error = ItemError::XmlSyntax(error.into());

            futures.push((
                Element::new(PSEUDO_DOCUMENT_ELEMENT.into(), vec![]),
                vec![spawn(async move { Err(error) })],
            ));
        }

        for node in document.children() {
            self.validate_svg_element(context, &base, site, node, true, &mut futures);
        }

        Ok(futures)
    }

    fn validate_svg_element(
        &self,
        context: &Arc<Context>,
        base: &Arc<Url>,
        site: &Arc<Url>,
        node: &Node,
        root: bool,
        futures: &mut Vec<ElementFuture>,
    ) {
        let Node::Element(element) = node else { return };

        let attributes = HashMap::from_iter(element.attributes());
        let config = context.config().site(site).validation().svg();
        let link_attributes = HREF_ATTRIBUTES
            .iter()
            .copied()
            .filter(|name| attributes.contains_key(name))
            .collect::<Vec<_>>();

        let mut items = if root
            && let Some(config) = config
            && !config
                .ignored_elements()
                .iter()
                .any(|pattern| pattern.is_match(element.name()))
        {
            [
                (element.namespace() != Some(SVG_NAMESPACE)).then(|| ItemError::InvalidNamespace {
                    actual: element.namespace().map(Into::into),
                    expected: SVG_NAMESPACE,
                }),
                (element.name() != SVG_ROOT_ELEMENT).then(|| ItemError::InvalidRootElement {
                    actual: element.name().into(),
                    expected: SVG_ROOT_ELEMENT,
                }),
            ]
            .into_iter()
            .flatten()
            .map(|error| spawn(async move { Err(error) }))
            .collect()
        } else {
            vec![]
        };

        for name in &link_attributes {
            if let Some(value) = attributes.get(name) {
                items.push(spawn(self.cloned().validate_element_link(
                    context.clone(),
                    value.to_string(),
                    base.clone(),
                    site.clone(),
                    None,
                )));
            }
        }

        let validation_result = if let Some(config) = config {
            muffy_validation::validate_html_element(
                element,
                config.ignored_attributes(),
                config.ignored_elements(),
            )
        } else {
            Ok(())
        };

        if let Err(error) = &validation_result {
            items.extend(Self::spawn_markup_errors(error));
        }

        if !items.is_empty() {
            futures.push((
                Self::create_output_element(
                    element,
                    &attributes,
                    link_attributes.iter().copied(),
                    &validation_result,
                ),
                items,
            ));
        }

        for node in element.children() {
            self.validate_svg_element(context, base, site, node, false, futures);
        }
    }

    fn validate_document_type(
        response: &Response,
        document_type: Option<DocumentType>,
    ) -> Result<Option<DocumentType>, ItemError> {
        let Some(value) = response.media_type()? else {
            return Ok(document_type);
        };
        let media_type = value.to_ascii_lowercase();

        Ok(match document_type {
            Some(DocumentType::Css) => {
                if media_type != "text/css" {
                    return Err(ItemError::ContentTypeInvalid {
                        actual: value.into(),
                        expected: "text/css",
                    });
                }

                document_type
            }
            Some(DocumentType::Html) => {
                if media_type != "text/html" {
                    return Err(ItemError::ContentTypeInvalid {
                        actual: value.into(),
                        expected: "text/html",
                    });
                }

                document_type
            }
            Some(DocumentType::Markdown) => {
                if media_type != markdown::MEDIA_TYPE {
                    return Err(ItemError::ContentTypeInvalid {
                        actual: value.into(),
                        expected: markdown::MEDIA_TYPE,
                    });
                }

                document_type
            }
            Some(DocumentType::Robots) => {
                if media_type != "text/plain" {
                    return Err(ItemError::ContentTypeInvalid {
                        actual: value.into(),
                        expected: "text/plain",
                    });
                }

                document_type
            }
            Some(DocumentType::Sitemap) => {
                if !media_type.ends_with("/xml") {
                    return Err(ItemError::ContentTypeInvalid {
                        actual: value.into(),
                        expected: "*/xml",
                    });
                }

                document_type
            }
            Some(DocumentType::Svg) => {
                if media_type != "image/svg+xml" {
                    return Err(ItemError::ContentTypeInvalid {
                        actual: value.into(),
                        expected: "image/svg+xml",
                    });
                }

                document_type
            }
            None => match media_type.as_str() {
                "text/css" => Some(DocumentType::Css),
                "text/html" => Some(DocumentType::Html),
                markdown::MEDIA_TYPE => Some(DocumentType::Markdown),
                "image/svg+xml" => Some(DocumentType::Svg),
                _ => None,
            },
        })
    }

    async fn has_fragment(
        &self,
        response: &Arc<Response>,
        document_type: DocumentType,
        fragment: &str,
    ) -> Result<bool, ItemError> {
        if document_type == DocumentType::Markdown {
            self.has_markdown_anchor(response, fragment).await
        } else {
            self.has_element(response, fragment).await
        }
    }

    async fn has_element(&self, response: &Arc<Response>, id: &str) -> Result<bool, ItemError> {
        Ok(self
            .0
            .document_parser
            .parse(response)
            .await?
            .children()
            .any(|node| Self::has_element_in_node(node, id)))
    }

    fn has_element_in_node(node: &Node, id: &str) -> bool {
        if let Node::Element(element) = &node {
            element
                .attributes()
                .any(|(name, value)| FRAGMENT_ATTRIBUTES.contains(&name) && value == id)
                || element
                    .children()
                    .any(|node| Self::has_element_in_node(node, id))
        } else {
            false
        }
    }

    async fn has_markdown_anchor(
        &self,
        response: &Arc<Response>,
        fragment: &str,
    ) -> Result<bool, ItemError> {
        let document = self.0.document_parser.parse(response).await?;

        Ok(document
            .children()
            .any(|node| Self::has_element_in_node(node, fragment))
            || markdown::anchors(&document).any(|anchor| anchor == fragment))
    }

    async fn is_in_root_directory(&self, path: &Path, directory: &Path) -> Result<bool, ItemError> {
        if !path.starts_with(directory) {
            return Ok(false);
        }

        // We resolve the closest existing ancestor so that files in existing
        // directories outside the root directory are not revealed.
        for path in path.ancestors() {
            if let Some(path) = self.0.file_system.canonicalize(path).await? {
                return Ok(path.starts_with(directory));
            }
        }

        Ok(false)
    }

    // GitHub shows README files on pages of their directories.
    async fn find_readme(&self, directory: &Path) -> Result<Option<PathBuf>, ItemError> {
        for path in markdown::README_FILES
            .iter()
            .map(|name| directory.join(name))
        {
            if self.0.file_system.file_type(&path).await? == Some(FileType::File) {
                return Ok(Some(path));
            }
        }

        Ok(None)
    }

    // We resolve links starting with slashes against the root directory as
    // GitHub does in repositories.
    fn resolve_local_link(context: &Context, link: &str, base: &Url) -> Result<Url, ItemError> {
        Ok(
            if link.starts_with('/')
                && let Some(directory) = context.config().root_directory()
            {
                Url::from_directory_path(directory)
                    .map_err(|()| ItemError::FileNotFound(directory.into()))?
                    .join(&format!(".{link}"))?
            } else {
                base.join(link)?
            },
        )
    }

    fn is_file_base(site: &Url, href: &str) -> bool {
        site.scheme() == FILE_SCHEME
            && Url::parse(href).is_ok_and(|url| url.scheme() == FILE_SCHEME)
    }

    // We normalize paths as a file can have many URLs. Also, percent-encoded
    // slashes can leave parent directories in converted paths.
    fn convert_file_url(url: &Url) -> Result<PathBuf, ItemError> {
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

    fn convert_file_path(path: &Path) -> Result<Url, ItemError> {
        Url::from_file_path(path).map_err(|()| ItemError::FileNotFound(path.into()))
    }

    fn collect_links(attributes: &HashMap<&str, &str>) -> Vec<(&'static str, Vec<String>)> {
        HREF_ATTRIBUTES
            .iter()
            .chain(&["src"])
            .filter_map(|name| Some((*name, vec![attributes.get(name)?.to_string()])))
            .chain(attributes.get("srcset").map(|value| {
                (
                    "srcset",
                    Self::parse_srcset(value).map(Into::into).collect(),
                )
            }))
            .collect()
    }

    fn parse_srcset(srcset: &str) -> impl Iterator<Item = &str> + '_ {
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

    fn spawn_markup_errors(error: &MarkupError) -> Vec<JoinHandle<Result<ItemOutput, ItemError>>> {
        let mut items = vec![];

        match error {
            MarkupError::UnknownTag(_) => {
                items.push(spawn({
                    let error = ItemError::Markup(error.clone());
                    async move { Err(error) }
                }));
            }
            MarkupError::InvalidElement {
                invalid_attributes,
                invalid_children,
                missing_attributes,
                missing_children,
            } => {
                for (name, errors) in invalid_attributes {
                    items.push(spawn({
                        let error = ItemError::Markup(MarkupError::InvalidElement {
                            invalid_attributes: [(name.clone(), errors.clone())].into(),
                            invalid_children: Default::default(),
                            missing_attributes: Default::default(),
                            missing_children: Default::default(),
                        });
                        async move { Err(error) }
                    }));
                }

                for (name, errors) in invalid_children {
                    items.push(spawn({
                        let error = ItemError::Markup(MarkupError::InvalidElement {
                            invalid_attributes: Default::default(),
                            invalid_children: [(name.clone(), errors.clone())].into(),
                            missing_attributes: Default::default(),
                            missing_children: Default::default(),
                        });
                        async move { Err(error) }
                    }));
                }

                if !missing_attributes.is_empty() {
                    items.push(spawn({
                        let error = ItemError::Markup(MarkupError::InvalidElement {
                            invalid_attributes: Default::default(),
                            invalid_children: Default::default(),
                            missing_attributes: missing_attributes.clone(),
                            missing_children: Default::default(),
                        });
                        async move { Err(error) }
                    }));
                }

                if !missing_children.is_empty() {
                    items.push(spawn({
                        let error = ItemError::Markup(MarkupError::InvalidElement {
                            invalid_attributes: Default::default(),
                            invalid_children: Default::default(),
                            missing_attributes: Default::default(),
                            missing_children: missing_children.clone(),
                        });
                        async move { Err(error) }
                    }));
                }
            }
        }

        items
    }

    fn create_output_element<'a>(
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
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        GlobalCache, MemoryCache, Metrics, MokaCache, SchemeConfig,
        config::{CacheConfig, Config, MarkupConfig, SiteConfig},
        document_parser::DocumentParser,
        file_system::{StubEntry, StubFileSystem},
        http_client::{BareHttpClient, StubHttpClient, build_stub_response},
        timer::StubTimer,
    };
    use alloc::collections::BTreeSet;
    use futures::{Stream, StreamExt};
    use http::{HeaderMap, HeaderName, HeaderValue, StatusCode};
    use indoc::indoc;
    use pretty_assertions::assert_eq;
    use regex::Regex;
    use url::Url;

    async fn validate(
        client: impl BareHttpClient + 'static,
        url: &str,
    ) -> Result<impl Stream<Item = Result<DocumentOutput, Error>>, Error> {
        validate_with_site(client, url, SiteConfig::default()).await
    }

    async fn validate_html_content(
        client: impl BareHttpClient + 'static,
        url: &str,
    ) -> Result<impl Stream<Item = Result<DocumentOutput, Error>>, Error> {
        validate_with_site(
            client,
            url,
            SiteConfig::default().set_validation(
                crate::ValidationConfig::default().set_html(Some(MarkupConfig::default())),
            ),
        )
        .await
    }

    async fn validate_svg_content(
        client: impl BareHttpClient + 'static,
        url: &str,
    ) -> Result<impl Stream<Item = Result<DocumentOutput, Error>>, Error> {
        validate_with_site(
            client,
            url,
            SiteConfig::default().set_validation(
                crate::ValidationConfig::default().set_svg(Some(MarkupConfig::default())),
            ),
        )
        .await
    }

    async fn validate_with_site(
        client: impl BareHttpClient + 'static,
        url: &str,
        site: SiteConfig,
    ) -> Result<impl Stream<Item = Result<DocumentOutput, Error>>, Error> {
        let url = Url::parse(url).unwrap();

        WebValidator::new(
            HttpClient::new(client, StubTimer::new(), Box::new(MokaCache::new(0))),
            StubFileSystem::new(Default::default()),
            DocumentParser::new(MokaCache::new(0)),
        )
        .validate(&Config::new(
            vec![url.clone()],
            Default::default(),
            [(
                url.host_str().unwrap_or_default().into(),
                [(
                    "".into(),
                    site.set_recursive(true).set_max_redirects(1 << 32).into(),
                )]
                .into(),
            )]
            .into(),
        ))
        .await
    }

    async fn collect_metrics(
        documents: &mut (impl Stream<Item = Result<DocumentOutput, Error>> + Unpin),
    ) -> (Metrics, Metrics) {
        let mut document_metrics = Metrics::default();
        let mut element_metrics = Metrics::default();

        while let Some(document) = documents.next().await {
            let document = document.unwrap();

            document_metrics.add(document.metrics().has_error());
            element_metrics.merge(&document.metrics());
        }

        (document_metrics, element_metrics)
    }

    async fn collect_results(
        documents: &mut (impl Stream<Item = Result<DocumentOutput, Error>> + Unpin),
    ) -> Vec<(String, Vec<Result<(), String>>)> {
        documents
            .map(|document| {
                let document = document.unwrap();

                (
                    document.url().to_string(),
                    document
                        .elements()
                        .flat_map(ElementOutput::results)
                        .map(|result| result.as_ref().map(|_| ()).map_err(ToString::to_string))
                        .collect(),
                )
            })
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .sorted()
            .collect()
    }

    async fn collect_errors(
        documents: &mut (impl Stream<Item = Result<DocumentOutput, Error>> + Unpin),
    ) -> BTreeSet<String> {
        let mut errors = BTreeSet::new();

        while let Some(document) = documents.next().await {
            for element in document.unwrap().elements() {
                for result in element.results() {
                    if let Err(
                        error @ (ItemError::Css(_)
                        | ItemError::CssSyntax(_)
                        | ItemError::Markup(_)
                        | ItemError::InvalidNamespace { .. }
                        | ItemError::InvalidRootElement { .. }
                        | ItemError::XmlSyntax(_)),
                    ) = result
                    {
                        errors.insert(error.to_string());
                    }
                }
            }
        }

        errors
    }

    #[tokio::test]
    async fn validate_site() {
        let mut documents = validate(
            StubHttpClient::new(
                [
                    build_stub_response(
                        "https://foo.com/robots.txt",
                        StatusCode::OK,
                        Default::default(),
                        Default::default(),
                    ),
                    build_stub_response(
                        "https://foo.com",
                        StatusCode::OK,
                        HeaderMap::from_iter([(
                            HeaderName::from_static("content-type"),
                            HeaderValue::from_static("text/html"),
                        )]),
                        Default::default(),
                    ),
                ]
                .into_iter()
                .collect(),
            ),
            "https://foo.com",
        )
        .await
        .unwrap();

        assert_eq!(
            collect_metrics(&mut documents).await,
            (Metrics::new(2, 0), Metrics::new(0, 0))
        );
    }

    #[tokio::test]
    async fn validate_document_not_found() {
        let result = validate(
            StubHttpClient::new(
                [
                    build_stub_response(
                        "https://foo.com/robots.txt",
                        StatusCode::OK,
                        Default::default(),
                        Default::default(),
                    ),
                    build_stub_response(
                        "https://foo.com",
                        StatusCode::NOT_FOUND,
                        Default::default(),
                        Default::default(),
                    ),
                ]
                .into_iter()
                .collect(),
            ),
            "https://foo.com",
        )
        .await;

        assert!(matches!(
            result,
            Err(Error::Item(ItemError::HttpStatus(StatusCode::NOT_FOUND)))
        ));
    }

    #[tokio::test]
    async fn validate_two_documents() {
        let html_headers = HeaderMap::from_iter([(
            HeaderName::from_static("content-type"),
            HeaderValue::from_static("text/html"),
        )]);
        let mut documents = validate(
            StubHttpClient::new(
                [
                    build_stub_response(
                        "https://foo.com/robots.txt",
                        StatusCode::OK,
                        Default::default(),
                        Default::default(),
                    ),
                    build_stub_response(
                        "https://foo.com",
                        StatusCode::OK,
                        html_headers.clone(),
                        r#"<a href="https://foo.com/bar"/>" "#.as_bytes().to_vec(),
                    ),
                    build_stub_response(
                        "https://foo.com/bar",
                        StatusCode::OK,
                        html_headers,
                        Default::default(),
                    ),
                ]
                .into_iter()
                .collect(),
            ),
            "https://foo.com",
        )
        .await
        .unwrap();

        assert_eq!(
            collect_metrics(&mut documents).await,
            (Metrics::new(3, 0), Metrics::new(1, 0))
        );
    }

    #[tokio::test]
    async fn validate_base_element() {
        let html_headers = HeaderMap::from_iter([(
            HeaderName::from_static("content-type"),
            HeaderValue::from_static("text/html"),
        )]);
        let mut documents = validate(
            StubHttpClient::new(
                [
                    build_stub_response(
                        "https://foo.com/robots.txt",
                        StatusCode::OK,
                        Default::default(),
                        Default::default(),
                    ),
                    build_stub_response(
                        "https://foo.com",
                        StatusCode::OK,
                        html_headers.clone(),
                        indoc! {r#"
                            <html>
                                <head>
                                    <base href="https://foo.com/foo/" />
                                </head>
                                <body>
                                    <a href="bar" />
                                </body>
                            </html>
                        "#}
                        .as_bytes()
                        .to_vec(),
                    ),
                    build_stub_response(
                        "https://foo.com/foo/bar",
                        StatusCode::OK,
                        html_headers,
                        Default::default(),
                    ),
                ]
                .into_iter()
                .collect(),
            ),
            "https://foo.com",
        )
        .await
        .unwrap();

        assert_eq!(
            collect_metrics(&mut documents).await,
            (Metrics::new(3, 0), Metrics::new(1, 0))
        );
    }

    #[tokio::test]
    async fn validate_base_element_with_relative_href() {
        let html_headers = HeaderMap::from_iter([(
            HeaderName::from_static("content-type"),
            HeaderValue::from_static("text/html"),
        )]);
        let mut documents = validate(
            StubHttpClient::new(
                [
                    build_stub_response(
                        "https://foo.com/robots.txt",
                        StatusCode::OK,
                        Default::default(),
                        Default::default(),
                    ),
                    build_stub_response(
                        "https://foo.com",
                        StatusCode::OK,
                        html_headers.clone(),
                        indoc! {r#"
                            <html>
                                <head>
                                    <base href="/foo/" />
                                </head>
                                <body>
                                    <a href="bar" />
                                </body>
                            </html>
                        "#}
                        .as_bytes()
                        .to_vec(),
                    ),
                    build_stub_response(
                        "https://foo.com/foo/bar",
                        StatusCode::OK,
                        html_headers,
                        Default::default(),
                    ),
                ]
                .into_iter()
                .collect(),
            ),
            "https://foo.com",
        )
        .await
        .unwrap();

        assert_eq!(
            collect_metrics(&mut documents).await,
            (Metrics::new(3, 0), Metrics::new(1, 0))
        );
    }

    #[tokio::test]
    async fn validate_base_element_without_href() {
        let html_headers = HeaderMap::from_iter([(
            HeaderName::from_static("content-type"),
            HeaderValue::from_static("text/html"),
        )]);
        let mut documents = validate(
            StubHttpClient::new(
                [
                    build_stub_response(
                        "https://foo.com/robots.txt",
                        StatusCode::OK,
                        Default::default(),
                        Default::default(),
                    ),
                    build_stub_response(
                        "https://foo.com",
                        StatusCode::OK,
                        html_headers.clone(),
                        indoc! {r#"
                            <html>
                                <head>
                                    <base />
                                </head>
                                <body>
                                    <a href="bar" />
                                </body>
                            </html>
                        "#}
                        .as_bytes()
                        .to_vec(),
                    ),
                    build_stub_response(
                        "https://foo.com/bar",
                        StatusCode::OK,
                        html_headers,
                        Default::default(),
                    ),
                ]
                .into_iter()
                .collect(),
            ),
            "https://foo.com",
        )
        .await
        .unwrap();

        assert_eq!(
            collect_metrics(&mut documents).await,
            (Metrics::new(3, 0), Metrics::new(1, 0))
        );
    }

    #[tokio::test]
    async fn validate_invalid_html_content() {
        let mut documents = validate_html_content(
            StubHttpClient::new(
                [
                    build_stub_response(
                        "https://foo.com/robots.txt",
                        StatusCode::OK,
                        Default::default(),
                        Default::default(),
                    ),
                    build_stub_response(
                        "https://foo.com",
                        StatusCode::OK,
                        HeaderMap::from_iter([(
                            HeaderName::from_static("content-type"),
                            HeaderValue::from_static("text/html"),
                        )]),
                        indoc! {r#"
                            <html>
                                <head>
                                    <title>foo</title>
                                    <meta name="description">
                                </head>
                                <body>
                                    <div foo="bar"></div>
                                    <ul><p></p></ul>
                                    <picture></picture>
                                </body>
                            </html>
                        "#}
                        .as_bytes()
                        .to_vec(),
                    ),
                ]
                .into_iter()
                .collect(),
            ),
            "https://foo.com",
        )
        .await
        .unwrap();

        assert_eq!(
            collect_errors(&mut documents).await,
            [
                "invalid attributes: foo (not allowed)".into(),
                "invalid children: p (not allowed)".into(),
                "missing attributes: content".into(),
                "missing children: img".into(),
            ]
            .into()
        );
    }

    #[tokio::test]
    async fn validate_valid_html_content() {
        let mut documents = validate_html_content(
            StubHttpClient::new(
                [
                    build_stub_response(
                        "https://foo.com/robots.txt",
                        StatusCode::OK,
                        Default::default(),
                        Default::default(),
                    ),
                    build_stub_response(
                        "https://foo.com",
                        StatusCode::OK,
                        HeaderMap::from_iter([(
                            HeaderName::from_static("content-type"),
                            HeaderValue::from_static("text/html"),
                        )]),
                        indoc! {r#"
                            <html>
                                <head>
                                    <title>foo</title>
                                </head>
                                <body>
                                    <div id="bar"></div>
                                </body>
                            </html>
                        "#}
                        .as_bytes()
                        .to_vec(),
                    ),
                ]
                .into_iter()
                .collect(),
            ),
            "https://foo.com",
        )
        .await
        .unwrap();

        assert_eq!(
            collect_metrics(&mut documents).await,
            (Metrics::new(2, 0), Metrics::new(0, 0))
        );
    }

    #[tokio::test]
    async fn validate_invalid_html_content_with_base_element() {
        let mut documents = validate_html_content(
            StubHttpClient::new(
                [
                    build_stub_response(
                        "https://foo.com/robots.txt",
                        StatusCode::OK,
                        Default::default(),
                        Default::default(),
                    ),
                    build_stub_response(
                        "https://foo.com",
                        StatusCode::OK,
                        HeaderMap::from_iter([(
                            HeaderName::from_static("content-type"),
                            HeaderValue::from_static("text/html"),
                        )]),
                        indoc! {r#"
                            <html>
                                <head>
                                    <title>foo</title>
                                    <base href="https://bar.com/">
                                </head>
                                <body>
                                    <div foo="bar"></div>
                                </body>
                            </html>
                        "#}
                        .as_bytes()
                        .to_vec(),
                    ),
                ]
                .into_iter()
                .collect(),
            ),
            "https://foo.com",
        )
        .await
        .unwrap();

        assert_eq!(
            collect_errors(&mut documents).await,
            ["invalid attributes: foo (not allowed)".into()].into()
        );
    }

    #[tokio::test]
    async fn validate_base_element_with_invalid_href() {
        let html_headers = HeaderMap::from_iter([(
            HeaderName::from_static("content-type"),
            HeaderValue::from_static("text/html"),
        )]);
        let mut documents = validate(
            StubHttpClient::new(
                [
                    build_stub_response(
                        "https://foo.com/robots.txt",
                        StatusCode::OK,
                        Default::default(),
                        Default::default(),
                    ),
                    build_stub_response(
                        "https://foo.com",
                        StatusCode::OK,
                        html_headers.clone(),
                        indoc! {r#"
                            <html>
                                <head>
                                    <base href="::::" />
                                </head>
                                <body>
                                    <a href="bar" />
                                </body>
                            </html>
                        "#}
                        .as_bytes()
                        .to_vec(),
                    ),
                    build_stub_response(
                        "https://foo.com/bar",
                        StatusCode::OK,
                        html_headers,
                        Default::default(),
                    ),
                ]
                .into_iter()
                .collect(),
            ),
            "https://foo.com",
        )
        .await
        .unwrap();

        assert_eq!(
            collect_metrics(&mut documents).await,
            (Metrics::new(3, 0), Metrics::new(1, 0))
        );
    }

    #[tokio::test]
    async fn validate_multiple_base_elements() {
        let html_headers = HeaderMap::from_iter([(
            HeaderName::from_static("content-type"),
            HeaderValue::from_static("text/html"),
        )]);
        let mut documents = validate(
            StubHttpClient::new(
                [
                    build_stub_response(
                        "https://foo.com/robots.txt",
                        StatusCode::OK,
                        Default::default(),
                        Default::default(),
                    ),
                    build_stub_response(
                        "https://foo.com",
                        StatusCode::OK,
                        html_headers.clone(),
                        indoc! {r#"
                            <html>
                                <head>
                                    <base href="https://foo.com/foo/" />
                                    <base href="https://foo.com/ignored/" />
                                </head>
                                <body>
                                    <a href="bar" />
                                </body>
                            </html>
                        "#}
                        .as_bytes()
                        .to_vec(),
                    ),
                    build_stub_response(
                        "https://foo.com/foo/bar",
                        StatusCode::OK,
                        html_headers,
                        Default::default(),
                    ),
                ]
                .into_iter()
                .collect(),
            ),
            "https://foo.com",
        )
        .await
        .unwrap();

        assert_eq!(
            collect_metrics(&mut documents).await,
            (Metrics::new(3, 0), Metrics::new(1, 0))
        );
    }

    #[tokio::test]
    async fn validate_two_links_in_document() {
        let html_headers = HeaderMap::from_iter([(
            HeaderName::from_static("content-type"),
            HeaderValue::from_static("text/html"),
        )]);
        let mut documents = validate(
            StubHttpClient::new(
                [
                    build_stub_response(
                        "https://foo.com/robots.txt",
                        StatusCode::OK,
                        Default::default(),
                        Default::default(),
                    ),
                    build_stub_response(
                        "https://foo.com",
                        StatusCode::OK,
                        html_headers.clone(),
                        r#"
                        <a href="https://foo.com/bar"/>
                        <a href="https://foo.com/baz"/>
                    "#
                        .as_bytes()
                        .to_vec(),
                    ),
                    build_stub_response(
                        "https://foo.com/bar",
                        StatusCode::OK,
                        html_headers.clone(),
                        Default::default(),
                    ),
                    build_stub_response(
                        "https://foo.com/baz",
                        StatusCode::OK,
                        html_headers,
                        Default::default(),
                    ),
                ]
                .into_iter()
                .collect(),
            ),
            "https://foo.com",
        )
        .await
        .unwrap();

        assert_eq!(
            collect_metrics(&mut documents).await,
            (Metrics::new(4, 0), Metrics::new(2, 0))
        );
    }

    #[tokio::test]
    async fn validate_links_recursively() {
        let html_headers = HeaderMap::from_iter([(
            HeaderName::from_static("content-type"),
            HeaderValue::from_static("text/html"),
        )]);
        let mut documents = validate(
            StubHttpClient::new(
                [
                    build_stub_response(
                        "https://foo.com/robots.txt",
                        StatusCode::OK,
                        Default::default(),
                        Default::default(),
                    ),
                    build_stub_response(
                        "https://foo.com",
                        StatusCode::OK,
                        html_headers.clone(),
                        r#"<a href="https://foo.com/bar"/>"#.as_bytes().to_vec(),
                    ),
                    build_stub_response(
                        "https://foo.com/bar",
                        StatusCode::OK,
                        html_headers.clone(),
                        r#"<a href="https://foo.com"/>"#.as_bytes().to_vec(),
                    ),
                ]
                .into_iter()
                .collect(),
            ),
            "https://foo.com",
        )
        .await
        .unwrap();

        assert_eq!(
            collect_metrics(&mut documents).await,
            (Metrics::new(3, 0), Metrics::new(2, 0))
        );
    }

    #[tokio::test]
    async fn validate_fragment_for_html() {
        let html_headers = HeaderMap::from_iter([(
            HeaderName::from_static("content-type"),
            HeaderValue::from_static("text/html"),
        )]);
        let mut documents = validate(
            StubHttpClient::new(
                [
                    build_stub_response(
                        "https://foo.com/robots.txt",
                        StatusCode::OK,
                        Default::default(),
                        Default::default(),
                    ),
                    build_stub_response(
                        "https://foo.com",
                        StatusCode::OK,
                        html_headers.clone(),
                        indoc!(
                            r#"
                            <a href="https://foo.com#foo"/>
                            <div id="foo" />
                        "#
                        )
                        .as_bytes()
                        .into(),
                    ),
                ]
                .into_iter()
                .collect(),
            ),
            "https://foo.com",
        )
        .await
        .unwrap();

        assert_eq!(
            collect_metrics(&mut documents).await,
            (Metrics::new(2, 0), Metrics::new(1, 0))
        );
    }

    #[tokio::test]
    async fn validate_srcset() {
        let html_headers = HeaderMap::from_iter([(
            HeaderName::from_static("content-type"),
            HeaderValue::from_static("text/html"),
        )]);
        let image_headers = HeaderMap::from_iter([(
            HeaderName::from_static("content-type"),
            HeaderValue::from_static("image/png"),
        )]);

        let mut documents = validate(
            StubHttpClient::new(
                [
                    build_stub_response(
                        "https://foo.com/robots.txt",
                        StatusCode::OK,
                        Default::default(),
                        Default::default(),
                    ),
                    build_stub_response(
                        "https://foo.com",
                        StatusCode::OK,
                        html_headers.clone(),
                        indoc!(
                            r#"
                            <img src="/foo.png" srcset="/bar.png, /baz.png 2x, /qux.png 800w">
                            "#
                        )
                        .as_bytes()
                        .into(),
                    ),
                    build_stub_response(
                        "https://foo.com/foo.png",
                        StatusCode::OK,
                        image_headers.clone(),
                        Default::default(),
                    ),
                    build_stub_response(
                        "https://foo.com/bar.png",
                        StatusCode::OK,
                        image_headers.clone(),
                        Default::default(),
                    ),
                    build_stub_response(
                        "https://foo.com/baz.png",
                        StatusCode::OK,
                        image_headers.clone(),
                        Default::default(),
                    ),
                    build_stub_response(
                        "https://foo.com/qux.png",
                        StatusCode::OK,
                        image_headers.clone(),
                        Default::default(),
                    ),
                ]
                .into_iter()
                .collect(),
            ),
            "https://foo.com",
        )
        .await
        .unwrap();

        assert_eq!(
            collect_metrics(&mut documents).await,
            (Metrics::new(2, 0), Metrics::new(4, 0))
        );
    }

    #[tokio::test]
    async fn validate_meta_element_with_link_property() {
        let html_headers = HeaderMap::from_iter([(
            HeaderName::from_static("content-type"),
            HeaderValue::from_static("text/html"),
        )]);
        let image_headers = HeaderMap::from_iter([(
            HeaderName::from_static("content-type"),
            HeaderValue::from_static("image/png"),
        )]);
        let mut documents = validate(
            StubHttpClient::new(
                [
                    build_stub_response(
                        "https://foo.com/robots.txt",
                        StatusCode::OK,
                        Default::default(),
                        Default::default(),
                    ),
                    build_stub_response(
                        "https://foo.com",
                        StatusCode::OK,
                        html_headers.clone(),
                        indoc!(
                            r#"
                            <meta property="og:image" content="https://foo.com/og.png" />
                            "#
                        )
                        .as_bytes()
                        .into(),
                    ),
                    build_stub_response(
                        "https://foo.com/og.png",
                        StatusCode::OK,
                        image_headers,
                        Default::default(),
                    ),
                ]
                .into_iter()
                .collect(),
            ),
            "https://foo.com",
        )
        .await
        .unwrap();

        assert_eq!(
            collect_metrics(&mut documents).await,
            (Metrics::new(2, 0), Metrics::new(1, 0))
        );
    }

    #[tokio::test]
    async fn validate_meta_element_with_non_link_property() {
        let html_headers = HeaderMap::from_iter([(
            HeaderName::from_static("content-type"),
            HeaderValue::from_static("text/html"),
        )]);
        let mut documents = validate(
            StubHttpClient::new(
                [
                    build_stub_response(
                        "https://foo.com/robots.txt",
                        StatusCode::OK,
                        Default::default(),
                        Default::default(),
                    ),
                    build_stub_response(
                        "https://foo.com",
                        StatusCode::OK,
                        html_headers,
                        indoc!(
                            r#"
                            <meta property="og:title" content="https://foo.com/ignored" />
                            "#
                        )
                        .as_bytes()
                        .into(),
                    ),
                ]
                .into_iter()
                .collect(),
            ),
            "https://foo.com",
        )
        .await
        .unwrap();

        assert_eq!(
            collect_metrics(&mut documents).await,
            (Metrics::new(2, 0), Metrics::new(0, 0))
        );
    }

    #[tokio::test]
    async fn validate_document_not_belonging_to_roots() {
        let html_headers = HeaderMap::from_iter([(
            HeaderName::from_static("content-type"),
            HeaderValue::from_static("text/html"),
        )]);
        let mut documents = validate(
            StubHttpClient::new(
                [
                    build_stub_response(
                        "https://foo.com/robots.txt",
                        StatusCode::OK,
                        Default::default(),
                        Default::default(),
                    ),
                    build_stub_response(
                        "https://foo.com",
                        StatusCode::OK,
                        html_headers.clone(),
                        r#"<a href="https://bar.com" />"#.as_bytes().into(),
                    ),
                    build_stub_response(
                        "https://bar.com/robots.txt",
                        StatusCode::OK,
                        Default::default(),
                        Default::default(),
                    ),
                    build_stub_response(
                        "https://bar.com",
                        StatusCode::OK,
                        html_headers,
                        Default::default(),
                    ),
                ]
                .into_iter()
                .collect(),
            ),
            "https://foo.com",
        )
        .await
        .unwrap();

        assert_eq!(
            collect_metrics(&mut documents).await,
            (Metrics::new(2, 0), Metrics::new(1, 0))
        );
    }

    #[tokio::test]
    async fn validate_link_redirected_to_another_site() {
        let cache = MemoryCache::new(1 << 8);

        cache
            .set(
                "https://foo.com/page".into(),
                Ok(Arc::new(
                    Response::new(
                        Url::parse("https://foo.com/page").unwrap(),
                        StatusCode::NOT_FOUND,
                        Default::default(),
                        Default::default(),
                        Default::default(),
                    )
                    .into(),
                )),
            )
            .await
            .unwrap();

        let mut documents = WebValidator::new(
            HttpClient::new(
                StubHttpClient::new(
                    [
                        build_stub_response(
                            "https://foo.com/robots.txt",
                            StatusCode::OK,
                            Default::default(),
                            Default::default(),
                        ),
                        build_stub_response(
                            "https://foo.com",
                            StatusCode::OK,
                            HeaderMap::from_iter([(
                                HeaderName::from_static("content-type"),
                                HeaderValue::from_static("text/html"),
                            )]),
                            r#"<a href="https://bar.com" />"#.as_bytes().into(),
                        ),
                        build_stub_response(
                            "https://bar.com/robots.txt",
                            StatusCode::OK,
                            Default::default(),
                            Default::default(),
                        ),
                        build_stub_response(
                            "https://bar.com",
                            StatusCode::MOVED_PERMANENTLY,
                            HeaderMap::from_iter([(
                                HeaderName::from_static("location"),
                                HeaderValue::from_static("https://foo.com/page"),
                            )]),
                            Default::default(),
                        ),
                        build_stub_response(
                            "https://foo.com/page",
                            StatusCode::OK,
                            Default::default(),
                            Default::default(),
                        ),
                    ]
                    .into_iter()
                    .collect(),
                ),
                StubTimer::new(),
                Box::new(cache),
            ),
            StubFileSystem::new(Default::default()),
            DocumentParser::new(MokaCache::new(0)),
        )
        .validate(&Config::new(
            vec![Url::parse("https://foo.com").unwrap()],
            SiteConfig::default()
                .set_cache(CacheConfig::default().set_max_age(Duration::from_hours(1)))
                .set_max_redirects(1)
                .into(),
            [(
                "foo.com".into(),
                [("".into(), SiteConfig::default().set_recursive(true).into())].into(),
            )]
            .into(),
        ))
        .await
        .unwrap();

        assert_eq!(
            collect_metrics(&mut documents).await,
            (Metrics::new(2, 0), Metrics::new(1, 0))
        );
    }

    #[tokio::test]
    async fn validate_missing_fragment_for_html() {
        let html_headers = HeaderMap::from_iter([(
            HeaderName::from_static("content-type"),
            HeaderValue::from_static("text/html"),
        )]);
        let mut documents = validate(
            StubHttpClient::new(
                [
                    build_stub_response(
                        "https://foo.com/robots.txt",
                        StatusCode::OK,
                        Default::default(),
                        Default::default(),
                    ),
                    build_stub_response(
                        "https://foo.com",
                        StatusCode::OK,
                        html_headers.clone(),
                        r#"<a href="https://foo.com#foo"/>"#.as_bytes().to_vec(),
                    ),
                ]
                .into_iter()
                .collect(),
            ),
            "https://foo.com",
        )
        .await
        .unwrap();

        assert_eq!(
            collect_metrics(&mut documents).await,
            (Metrics::new(1, 1), Metrics::new(0, 1))
        );
    }

    #[tokio::test]
    async fn validate_ignored_fragment_for_html() {
        let url = Url::parse("https://foo.com").unwrap();
        let mut documents = WebValidator::new(
            HttpClient::new(
                StubHttpClient::new(
                    [
                        build_stub_response(
                            "https://foo.com/robots.txt",
                            StatusCode::OK,
                            Default::default(),
                            Default::default(),
                        ),
                        build_stub_response(
                            url.as_str(),
                            StatusCode::OK,
                            HeaderMap::from_iter([(
                                HeaderName::from_static("content-type"),
                                HeaderValue::from_static("text/html"),
                            )]),
                            r#"<a href="https://foo.com#foo"/>"#.as_bytes().to_vec(),
                        ),
                    ]
                    .into_iter()
                    .collect(),
                ),
                StubTimer::new(),
                Box::new(MokaCache::new(0)),
            ),
            StubFileSystem::new(Default::default()),
            DocumentParser::new(MokaCache::new(0)),
        )
        .validate(&Config::new(
            vec![url.clone()],
            Default::default(),
            [(
                url.host_str().unwrap_or_default().into(),
                [(
                    "".into(),
                    SiteConfig::default()
                        .set_recursive(true)
                        .set_ignored_fragments(vec![Regex::new("^(?:foo)$").unwrap()])
                        .into(),
                )]
                .into(),
            )]
            .into(),
        ))
        .await
        .unwrap();

        assert_eq!(
            collect_metrics(&mut documents).await,
            (Metrics::new(2, 0), Metrics::new(1, 0))
        );
    }

    #[tokio::test]
    async fn validate_missing_fragment_with_unmatched_pattern_for_html() {
        let mut documents = validate_with_site(
            StubHttpClient::new(
                [
                    build_stub_response(
                        "https://foo.com/robots.txt",
                        StatusCode::OK,
                        Default::default(),
                        Default::default(),
                    ),
                    build_stub_response(
                        "https://foo.com",
                        StatusCode::OK,
                        HeaderMap::from_iter([(
                            HeaderName::from_static("content-type"),
                            HeaderValue::from_static("text/html"),
                        )]),
                        r#"<a href="https://foo.com#foo"/>"#.as_bytes().to_vec(),
                    ),
                ]
                .into_iter()
                .collect(),
            ),
            "https://foo.com",
            SiteConfig::default().set_ignored_fragments(vec![Regex::new("^(?:bar)$").unwrap()]),
        )
        .await
        .unwrap();

        assert_eq!(
            collect_metrics(&mut documents).await,
            (Metrics::new(1, 1), Metrics::new(0, 1))
        );
    }

    #[tokio::test]
    async fn resolve_link_with_ascii_tab() {
        let html_headers = HeaderMap::from_iter([(
            HeaderName::from_static("content-type"),
            HeaderValue::from_static("text/html"),
        )]);
        let mut documents = validate(
            StubHttpClient::new(
                [
                    build_stub_response(
                        "https://foo.com/robots.txt",
                        StatusCode::OK,
                        Default::default(),
                        Default::default(),
                    ),
                    build_stub_response(
                        "https://foo.com",
                        StatusCode::OK,
                        html_headers.clone(),
                        "<a href=\"https://foo.com/ba\tr\"/>".as_bytes().to_vec(),
                    ),
                    build_stub_response(
                        "https://foo.com/bar",
                        StatusCode::OK,
                        html_headers.clone(),
                        Default::default(),
                    ),
                ]
                .into_iter()
                .collect(),
            ),
            "https://foo.com",
        )
        .await
        .unwrap();

        assert_eq!(
            collect_metrics(&mut documents).await,
            (Metrics::new(3, 0), Metrics::new(1, 0))
        );
    }

    #[tokio::test]
    async fn resolve_link_with_newline() {
        let html_headers = HeaderMap::from_iter([(
            HeaderName::from_static("content-type"),
            HeaderValue::from_static("text/html"),
        )]);
        let mut documents = validate(
            StubHttpClient::new(
                [
                    build_stub_response(
                        "https://foo.com/robots.txt",
                        StatusCode::OK,
                        Default::default(),
                        Default::default(),
                    ),
                    build_stub_response(
                        "https://foo.com",
                        StatusCode::OK,
                        html_headers.clone(),
                        "<a href=\"https://foo.com/ba\nr\"/>".as_bytes().to_vec(),
                    ),
                    build_stub_response(
                        "https://foo.com/bar",
                        StatusCode::OK,
                        html_headers.clone(),
                        Default::default(),
                    ),
                ]
                .into_iter()
                .collect(),
            ),
            "https://foo.com",
        )
        .await
        .unwrap();

        assert_eq!(
            collect_metrics(&mut documents).await,
            (Metrics::new(3, 0), Metrics::new(1, 0))
        );
    }

    #[tokio::test]
    async fn validate_absolute_link_with_internal_whitespace() {
        let html_headers = HeaderMap::from_iter([(
            HeaderName::from_static("content-type"),
            HeaderValue::from_static("text/html"),
        )]);
        let mut documents = validate(
            StubHttpClient::new(
                [
                    build_stub_response(
                        "https://foo.com/robots.txt",
                        StatusCode::OK,
                        Default::default(),
                        Default::default(),
                    ),
                    build_stub_response(
                        "https://foo.com",
                        StatusCode::OK,
                        html_headers.clone(),
                        r#"<a href="https://foo.com/foo bar"/>"#.as_bytes().to_vec(),
                    ),
                    build_stub_response(
                        "https://foo.com/foo%20bar",
                        StatusCode::OK,
                        html_headers.clone(),
                        Default::default(),
                    ),
                ]
                .into_iter()
                .collect(),
            ),
            "https://foo.com",
        )
        .await
        .unwrap();

        assert_eq!(
            collect_metrics(&mut documents).await,
            (Metrics::new(3, 0), Metrics::new(1, 0))
        );
    }

    #[tokio::test]
    async fn resolve_scheme_relative_link_within_origin() {
        let html_headers = HeaderMap::from_iter([(
            HeaderName::from_static("content-type"),
            HeaderValue::from_static("text/html"),
        )]);
        let mut documents = validate(
            StubHttpClient::new(
                [
                    build_stub_response(
                        "https://foo.com/robots.txt",
                        StatusCode::OK,
                        Default::default(),
                        Default::default(),
                    ),
                    build_stub_response(
                        "https://foo.com",
                        StatusCode::OK,
                        html_headers.clone(),
                        r#"<a href="https:/other.com/x"/>"#.as_bytes().to_vec(),
                    ),
                    build_stub_response(
                        "https://foo.com/other.com/x",
                        StatusCode::OK,
                        html_headers.clone(),
                        Default::default(),
                    ),
                ]
                .into_iter()
                .collect(),
            ),
            "https://foo.com",
        )
        .await
        .unwrap();

        assert_eq!(
            collect_metrics(&mut documents).await,
            (Metrics::new(3, 0), Metrics::new(1, 0))
        );
    }

    #[tokio::test]
    async fn report_error_for_invalid_link() {
        let mut documents = validate(
            StubHttpClient::new(
                [
                    build_stub_response(
                        "https://foo.com/robots.txt",
                        StatusCode::OK,
                        Default::default(),
                        Default::default(),
                    ),
                    build_stub_response(
                        "https://foo.com",
                        StatusCode::OK,
                        HeaderMap::from_iter([(
                            HeaderName::from_static("content-type"),
                            HeaderValue::from_static("text/html"),
                        )]),
                        r#"<a href="http://[bad"/>"#.as_bytes().to_vec(),
                    ),
                ]
                .into_iter()
                .collect(),
            ),
            "https://foo.com",
        )
        .await
        .unwrap();

        assert_eq!(
            collect_metrics(&mut documents).await,
            (Metrics::new(1, 1), Metrics::new(0, 1))
        );
    }

    #[tokio::test]
    async fn validate_scheme() {
        let url = Url::parse("https://foo.com").unwrap();
        let mut documents = WebValidator::new(
            HttpClient::new(
                StubHttpClient::new(
                    [
                        build_stub_response(
                            "https://foo.com/robots.txt",
                            StatusCode::OK,
                            Default::default(),
                            Default::default(),
                        ),
                        build_stub_response(
                            url.as_str(),
                            StatusCode::OK,
                            HeaderMap::from_iter([(
                                HeaderName::from_static("content-type"),
                                HeaderValue::from_static("text/html"),
                            )]),
                            r#"
                                <a href="http://foo.com"/>
                            "#
                            .as_bytes()
                            .to_vec(),
                        ),
                    ]
                    .into_iter()
                    .collect(),
                ),
                StubTimer::new(),
                Box::new(MokaCache::new(0)),
            ),
            StubFileSystem::new(Default::default()),
            DocumentParser::new(MokaCache::new(0)),
        )
        .validate(&Config::new(
            vec![url.clone()],
            SiteConfig::default().into(),
            [(
                url.host_str().unwrap_or_default().into(),
                [(
                    "".into(),
                    SiteConfig::default()
                        .set_scheme(SchemeConfig::new(["https".into()].into()))
                        .set_recursive(true)
                        .into(),
                )]
                .into_iter()
                .collect(),
            )]
            .into_iter()
            .collect(),
        ))
        .await
        .unwrap();

        assert_eq!(
            collect_metrics(&mut documents).await,
            (Metrics::new(1, 1), Metrics::new(0, 1))
        );
    }

    #[tokio::test]
    async fn validate_ignored_link() {
        let url = Url::parse("https://foo.com").unwrap();
        let html_headers = HeaderMap::from_iter([(
            HeaderName::from_static("content-type"),
            HeaderValue::from_static("text/html"),
        )]);
        let mut documents = WebValidator::new(
            HttpClient::new(
                StubHttpClient::new(
                    [
                        build_stub_response(
                            "https://foo.com/robots.txt",
                            StatusCode::OK,
                            Default::default(),
                            Default::default(),
                        ),
                        build_stub_response(
                            url.as_str(),
                            StatusCode::OK,
                            html_headers.clone(),
                            r#"
                                <a href="https://foo.com/bar"/>
                            "#
                            .as_bytes()
                            .to_vec(),
                        ),
                        build_stub_response(
                            "https://foo.com/bar",
                            StatusCode::OK,
                            html_headers,
                            Default::default(),
                        ),
                    ]
                    .into_iter()
                    .collect(),
                ),
                StubTimer::new(),
                Box::new(MokaCache::new(0)),
            ),
            StubFileSystem::new(Default::default()),
            DocumentParser::new(MokaCache::new(0)),
        )
        .validate(
            &Config::new(
                vec![url.clone()],
                Default::default(),
                [(
                    url.host_str().unwrap_or_default().into(),
                    [("".into(), SiteConfig::default().set_recursive(true).into())]
                        .into_iter()
                        .collect(),
                )]
                .into_iter()
                .collect(),
            )
            .set_ignored_links(vec![Regex::new("bar").unwrap()]),
        )
        .await
        .unwrap();

        assert_eq!(
            collect_metrics(&mut documents).await,
            (Metrics::new(2, 0), Metrics::new(1, 0))
        );
    }

    #[tokio::test]
    async fn validate_ignored_link_with_invalid_scheme() {
        let url = Url::parse("https://foo.com").unwrap();
        let html_headers = HeaderMap::from_iter([(
            HeaderName::from_static("content-type"),
            HeaderValue::from_static("text/html"),
        )]);
        let mut documents = WebValidator::new(
            HttpClient::new(
                StubHttpClient::new(
                    [
                        build_stub_response(
                            "https://foo.com/robots.txt",
                            StatusCode::OK,
                            Default::default(),
                            Default::default(),
                        ),
                        build_stub_response(
                            url.as_str(),
                            StatusCode::OK,
                            html_headers.clone(),
                            r#"
                                <a href="http://foo.com/bar"/>
                            "#
                            .as_bytes()
                            .to_vec(),
                        ),
                    ]
                    .into_iter()
                    .collect(),
                ),
                StubTimer::new(),
                Box::new(MokaCache::new(0)),
            ),
            StubFileSystem::new(Default::default()),
            DocumentParser::new(MokaCache::new(0)),
        )
        .validate(
            &Config::new(
                vec![url.clone()],
                Default::default(),
                [(
                    url.host_str().unwrap_or_default().into(),
                    [(
                        "".into(),
                        SiteConfig::default()
                            .set_scheme(SchemeConfig::new(["https".into()].into()))
                            .set_recursive(true)
                            .into(),
                    )]
                    .into_iter()
                    .collect(),
                )]
                .into_iter()
                .collect(),
            )
            .set_ignored_links(vec![Regex::new("bar").unwrap()]),
        )
        .await
        .unwrap();

        assert_eq!(
            collect_metrics(&mut documents).await,
            (Metrics::new(2, 0), Metrics::new(1, 0))
        );
    }

    #[tokio::test]
    async fn validate_link_with_file_scheme() {
        let url = Url::parse("https://foo.com").unwrap();
        let site = SiteConfig::default()
            .set_scheme(SchemeConfig::new(["file".into(), "https".into()].into()));
        let mut documents = WebValidator::new(
            HttpClient::new(
                StubHttpClient::new(
                    [
                        build_stub_response(
                            "https://foo.com/robots.txt",
                            StatusCode::OK,
                            Default::default(),
                            Default::default(),
                        ),
                        build_stub_response(
                            url.as_str(),
                            StatusCode::OK,
                            HeaderMap::from_iter([(
                                HeaderName::from_static("content-type"),
                                HeaderValue::from_static("text/html"),
                            )]),
                            r#"
                                <a href="file:///foo/bar.md"/>
                            "#
                            .as_bytes()
                            .to_vec(),
                        ),
                    ]
                    .into_iter()
                    .collect(),
                ),
                StubTimer::new(),
                Box::new(MokaCache::new(0)),
            ),
            StubFileSystem::new([("/foo/bar.md".into(), StubEntry::File(vec![]))].into()),
            DocumentParser::new(MokaCache::new(0)),
        )
        .validate(&Config::new(
            vec![url.clone()],
            site.clone().into(),
            [(
                url.host_str().unwrap_or_default().into(),
                [("".into(), site.set_recursive(true).into())]
                    .into_iter()
                    .collect(),
            )]
            .into_iter()
            .collect(),
        ))
        .await
        .unwrap();

        assert_eq!(
            collect_results(&mut documents).await,
            [
                (
                    "https://foo.com/".into(),
                    vec![Err("invalid scheme \"file\"".into())]
                ),
                ("https://foo.com/robots.txt".into(), vec![]),
            ]
        );
    }

    #[tokio::test]
    async fn validate_ignored_link_with_file_scheme() {
        let url = Url::parse("https://foo.com").unwrap();
        let mut documents = WebValidator::new(
            HttpClient::new(
                StubHttpClient::new(
                    [
                        build_stub_response(
                            "https://foo.com/robots.txt",
                            StatusCode::OK,
                            Default::default(),
                            Default::default(),
                        ),
                        build_stub_response(
                            url.as_str(),
                            StatusCode::OK,
                            HeaderMap::from_iter([(
                                HeaderName::from_static("content-type"),
                                HeaderValue::from_static("text/html"),
                            )]),
                            r#"
                                <a href="file:///foo/bar.md"/>
                            "#
                            .as_bytes()
                            .to_vec(),
                        ),
                    ]
                    .into_iter()
                    .collect(),
                ),
                StubTimer::new(),
                Box::new(MokaCache::new(0)),
            ),
            StubFileSystem::new(Default::default()),
            DocumentParser::new(MokaCache::new(0)),
        )
        .validate(
            &Config::new(
                vec![url.clone()],
                Default::default(),
                [(
                    url.host_str().unwrap_or_default().into(),
                    [("".into(), SiteConfig::default().set_recursive(true).into())]
                        .into_iter()
                        .collect(),
                )]
                .into_iter()
                .collect(),
            )
            .set_ignored_links(vec![Regex::new("bar").unwrap()]),
        )
        .await
        .unwrap();

        assert_eq!(
            collect_results(&mut documents).await,
            [
                ("https://foo.com/".into(), vec![Ok(())]),
                ("https://foo.com/robots.txt".into(), vec![]),
            ]
        );
    }

    #[tokio::test]
    async fn validate_base_element_with_file_scheme() {
        let url = Url::parse("https://foo.com").unwrap();
        let mut documents = WebValidator::new(
            HttpClient::new(
                StubHttpClient::new(
                    [
                        build_stub_response(
                            "https://foo.com/robots.txt",
                            StatusCode::OK,
                            Default::default(),
                            Default::default(),
                        ),
                        build_stub_response(
                            url.as_str(),
                            StatusCode::OK,
                            HeaderMap::from_iter([(
                                HeaderName::from_static("content-type"),
                                HeaderValue::from_static("text/html"),
                            )]),
                            r#"
                                <base href="file:///foo/">
                                <a href="bar.md"/>
                            "#
                            .as_bytes()
                            .to_vec(),
                        ),
                    ]
                    .into_iter()
                    .collect(),
                ),
                StubTimer::new(),
                Box::new(MokaCache::new(0)),
            ),
            StubFileSystem::new([("/foo/bar.md".into(), StubEntry::File(vec![]))].into()),
            DocumentParser::new(MokaCache::new(0)),
        )
        .validate(
            &Config::new(
                vec![url.clone()],
                Default::default(),
                [(
                    url.host_str().unwrap_or_default().into(),
                    [("".into(), SiteConfig::default().set_recursive(true).into())]
                        .into_iter()
                        .collect(),
                )]
                .into_iter()
                .collect(),
            )
            .set_root_directory(Some("/foo".into())),
        )
        .await
        .unwrap();

        assert_eq!(
            collect_results(&mut documents).await,
            [
                (
                    "https://foo.com/".into(),
                    vec![Err("invalid scheme \"file\"".into())]
                ),
                ("https://foo.com/robots.txt".into(), vec![]),
            ]
        );
    }

    mod recursion {
        use super::*;
        use crate::http_client::{BareResponse, HttpClientError};
        use http::header::LOCATION;
        use pretty_assertions::assert_eq;

        async fn validate(
            client: impl BareHttpClient + 'static,
            root: &str,
            default: SiteConfig,
            sites: &[(&str, bool)],
        ) -> Vec<(String, Vec<Result<(), String>>)> {
            collect_results(
                &mut WebValidator::new(
                    HttpClient::new(client, StubTimer::new(), Box::new(MokaCache::new(0))),
                    StubFileSystem::new(Default::default()),
                    DocumentParser::new(MokaCache::new(0)),
                )
                .validate(&Config::new(
                    vec![Url::parse(root).unwrap()],
                    default.into(),
                    [(
                        "foo.com".into(),
                        sites
                            .iter()
                            .map(|&(path, recursive)| {
                                (
                                    path.into(),
                                    SiteConfig::default()
                                        .set_max_redirects(1)
                                        .set_recursive(recursive)
                                        .into(),
                                )
                            })
                            .collect(),
                    )]
                    .into(),
                ))
                .await
                .unwrap(),
            )
            .await
        }

        fn build_html_response(
            url: &str,
            body: &str,
        ) -> (String, Result<BareResponse, HttpClientError>) {
            build_stub_response(
                url,
                StatusCode::OK,
                HeaderMap::from_iter([(CONTENT_TYPE, HeaderValue::from_static("text/html"))]),
                body.into(),
            )
        }

        fn build_redirect_response(
            url: &str,
            location: &'static str,
        ) -> (String, Result<BareResponse, HttpClientError>) {
            build_stub_response(
                url,
                StatusCode::MOVED_PERMANENTLY,
                HeaderMap::from_iter([(LOCATION, HeaderValue::from_static(location))]),
                Default::default(),
            )
        }

        fn build_robots_response(url: &str) -> (String, Result<BareResponse, HttpClientError>) {
            build_stub_response(url, StatusCode::OK, Default::default(), Default::default())
        }

        #[tokio::test]
        async fn validate_non_recursive_site_in_recursive_site() {
            assert_eq!(
                validate(
                    StubHttpClient::new(
                        [
                            build_robots_response("https://foo.com/robots.txt"),
                            build_html_response("https://foo.com", r#"<a href="/bar"/>"#),
                            build_html_response("https://foo.com/bar", r#"<a href="/baz"/>"#),
                            build_html_response("https://foo.com/baz", ""),
                        ]
                        .into(),
                    ),
                    "https://foo.com",
                    Default::default(),
                    &[("/", true), ("/bar", false)],
                )
                .await,
                [
                    ("https://foo.com/".into(), vec![Ok(())]),
                    ("https://foo.com/robots.txt".into(), vec![]),
                ]
            );
        }

        #[tokio::test]
        async fn validate_recursive_site_in_non_recursive_site() {
            assert_eq!(
                validate(
                    StubHttpClient::new(
                        [
                            build_robots_response("https://foo.com/robots.txt"),
                            build_html_response(
                                "https://foo.com/bar",
                                r#"<a href="/"/><a href="/bar/baz"/>"#,
                            ),
                            build_html_response("https://foo.com/bar/baz", ""),
                            build_html_response("https://foo.com", r#"<a href="/qux"/>"#),
                        ]
                        .into(),
                    ),
                    "https://foo.com/bar",
                    Default::default(),
                    &[("/", false), ("/bar", true)],
                )
                .await,
                [
                    ("https://foo.com/bar".into(), vec![Ok(()), Ok(())]),
                    ("https://foo.com/bar/baz".into(), vec![]),
                ]
            );
        }

        #[tokio::test]
        async fn validate_link_with_recursive_default_site() {
            assert_eq!(
                validate(
                    StubHttpClient::new(
                        [
                            build_robots_response("https://foo.com/robots.txt"),
                            build_html_response(
                                "https://foo.com",
                                r#"<a href="https://bar.com"/>"#,
                            ),
                            build_robots_response("https://bar.com/robots.txt"),
                            build_html_response("https://bar.com", r#"<a href="/baz"/>"#),
                        ]
                        .into(),
                    ),
                    "https://foo.com",
                    SiteConfig::default().set_recursive(true),
                    &[("/", true)],
                )
                .await,
                [
                    ("https://foo.com/".into(), vec![Ok(())]),
                    ("https://foo.com/robots.txt".into(), vec![]),
                ]
            );
        }

        #[tokio::test]
        async fn validate_link_redirected_to_non_recursive_site() {
            assert_eq!(
                validate(
                    StubHttpClient::new(
                        [
                            build_robots_response("https://foo.com/robots.txt"),
                            build_html_response("https://foo.com", r#"<a href="/bar"/>"#),
                            build_redirect_response("https://foo.com/bar", "/bar/"),
                            build_html_response("https://foo.com/bar/", r#"<a href="/baz"/>"#),
                            build_html_response("https://foo.com/baz", ""),
                        ]
                        .into(),
                    ),
                    "https://foo.com",
                    Default::default(),
                    &[("/", true), ("/bar/", false)],
                )
                .await,
                [
                    ("https://foo.com/".into(), vec![Ok(())]),
                    ("https://foo.com/robots.txt".into(), vec![]),
                ]
            );
        }

        #[tokio::test]
        async fn validate_link_redirected_from_non_recursive_site() {
            assert_eq!(
                validate(
                    StubHttpClient::new(
                        [
                            build_robots_response("https://foo.com/robots.txt"),
                            build_html_response("https://foo.com", r#"<a href="/bar"/>"#),
                            build_redirect_response("https://foo.com/bar", "/baz"),
                            build_html_response("https://foo.com/baz", ""),
                        ]
                        .into(),
                    ),
                    "https://foo.com",
                    Default::default(),
                    &[("/", true), ("/bar", false)],
                )
                .await,
                [
                    ("https://foo.com/".into(), vec![Ok(())]),
                    ("https://foo.com/robots.txt".into(), vec![]),
                ]
            );
        }

        #[tokio::test]
        async fn validate_link_to_page_redirected_from_non_recursive_site() {
            assert_eq!(
                validate(
                    StubHttpClient::new(
                        [
                            build_robots_response("https://foo.com/robots.txt"),
                            build_html_response(
                                "https://foo.com",
                                r#"<a href="/bar"/><a href="/baz"/>"#,
                            ),
                            build_redirect_response("https://foo.com/bar", "/baz"),
                            build_html_response("https://foo.com/baz", ""),
                        ]
                        .into(),
                    ),
                    "https://foo.com",
                    Default::default(),
                    &[("/", true), ("/bar", false)],
                )
                .await,
                [
                    ("https://foo.com/".into(), vec![Ok(()), Ok(())]),
                    ("https://foo.com/baz".into(), vec![]),
                    ("https://foo.com/robots.txt".into(), vec![]),
                ]
            );
        }

        #[tokio::test]
        async fn validate_link_redirected_from_unknown_host() {
            assert_eq!(
                validate(
                    StubHttpClient::new(
                        [
                            build_robots_response("https://foo.com/robots.txt"),
                            build_html_response(
                                "https://foo.com",
                                r#"<a href="https://bar.com"/>"#,
                            ),
                            build_robots_response("https://bar.com/robots.txt"),
                            build_redirect_response("https://bar.com", "https://foo.com/bar"),
                            build_html_response("https://foo.com/bar", ""),
                        ]
                        .into(),
                    ),
                    "https://foo.com",
                    SiteConfig::default().set_max_redirects(1),
                    &[("/", true)],
                )
                .await,
                [
                    ("https://foo.com/".into(), vec![Ok(())]),
                    ("https://foo.com/robots.txt".into(), vec![]),
                ]
            );
        }

        #[tokio::test]
        async fn validate_root_redirected_to_unknown_host() {
            assert_eq!(
                validate(
                    StubHttpClient::new(
                        [
                            build_robots_response("https://foo.com/robots.txt"),
                            build_redirect_response("https://foo.com", "https://www.foo.com"),
                            build_robots_response("https://www.foo.com/robots.txt"),
                            build_html_response("https://www.foo.com", r#"<a href="/bar"/>"#),
                            build_html_response("https://www.foo.com/bar", r#"<a href="/baz"/>"#),
                        ]
                        .into(),
                    ),
                    "https://foo.com",
                    Default::default(),
                    &[("/", true)],
                )
                .await,
                [
                    ("https://foo.com/robots.txt".into(), vec![]),
                    ("https://www.foo.com/".into(), vec![Ok(())]),
                ]
            );
        }

        #[tokio::test]
        async fn report_broken_links_to_non_recursive_site() {
            assert_eq!(
                validate(
                    StubHttpClient::new(
                        [
                            build_robots_response("https://foo.com/robots.txt"),
                            build_html_response(
                                "https://foo.com",
                                r##"<a href="/bar#baz"/><a href="/bar/qux"/>"##,
                            ),
                            build_html_response("https://foo.com/bar", ""),
                            build_stub_response(
                                "https://foo.com/bar/qux",
                                StatusCode::NOT_FOUND,
                                Default::default(),
                                Default::default(),
                            ),
                        ]
                        .into(),
                    ),
                    "https://foo.com",
                    Default::default(),
                    &[("/", true), ("/bar", false)],
                )
                .await,
                [
                    (
                        "https://foo.com/".into(),
                        vec![
                            Err(ItemError::ElementNotFound("baz".into()).to_string()),
                            Err(ItemError::HttpStatus(StatusCode::NOT_FOUND).to_string()),
                        ],
                    ),
                    ("https://foo.com/robots.txt".into(), vec![]),
                ]
            );
        }
    }

    mod srcset {
        use super::*;
        use pretty_assertions::assert_eq;

        #[test]
        fn parse_url() {
            assert_eq!(
                WebValidator::parse_srcset("/foo.png").collect::<Vec<_>>(),
                ["/foo.png"]
            );
        }

        #[test]
        fn parse_url_with_descriptor() {
            assert_eq!(
                WebValidator::parse_srcset("/foo.png 2x").collect::<Vec<_>>(),
                ["/foo.png"]
            );
        }

        #[test]
        fn parse_multiple_urls() {
            assert_eq!(
                WebValidator::parse_srcset("/foo.png, /bar.png 2x, /baz.png 800w")
                    .collect::<Vec<_>>(),
                ["/foo.png", "/bar.png", "/baz.png"]
            );
        }

        #[test]
        fn skip_empty_entry() {
            assert_eq!(
                WebValidator::parse_srcset("/foo.png,, /bar.png").collect::<Vec<_>>(),
                ["/foo.png", "/bar.png"]
            );
        }

        #[test]
        fn skip_trailing_comma() {
            assert_eq!(
                WebValidator::parse_srcset("/foo.png,").collect::<Vec<_>>(),
                ["/foo.png"]
            );
        }

        #[test]
        fn parse_data_url() {
            assert_eq!(
                WebValidator::parse_srcset("data:image/png;base64,abc 2x, /bar.png")
                    .collect::<Vec<_>>(),
                ["data:image/png;base64,abc", "/bar.png"]
            );
        }

        #[test]
        fn parse_urls_with_width_descriptors() {
            assert_eq!(
                WebValidator::parse_srcset("small.jpg 500w, medium.jpg 1000w, large.jpg 1500w")
                    .collect::<Vec<_>>(),
                ["small.jpg", "medium.jpg", "large.jpg"]
            );
        }
    }

    mod css {
        use super::*;
        use pretty_assertions::assert_eq;

        fn build_headers(content_type: &'static str) -> HeaderMap {
            HeaderMap::from_iter([(
                HeaderName::from_static("content-type"),
                HeaderValue::from_static(content_type),
            )])
        }

        #[tokio::test]
        async fn validate_css_document() {
            let mut documents = validate(
                StubHttpClient::new(
                    [
                        build_stub_response(
                            "https://foo.com/robots.txt",
                            StatusCode::OK,
                            Default::default(),
                            Default::default(),
                        ),
                        build_stub_response(
                            "https://foo.com",
                            StatusCode::OK,
                            build_headers("text/css"),
                            b"a { background: url(bar.png); }".to_vec(),
                        ),
                        build_stub_response(
                            "https://foo.com/bar.png",
                            StatusCode::OK,
                            build_headers("image/png"),
                            Default::default(),
                        ),
                    ]
                    .into_iter()
                    .collect(),
                ),
                "https://foo.com",
            )
            .await
            .unwrap();

            assert_eq!(
                collect_metrics(&mut documents).await,
                (Metrics::new(2, 0), Metrics::new(1, 0))
            );
        }

        #[tokio::test]
        async fn validate_relative_url() {
            let mut documents = validate(
                StubHttpClient::new(
                    [
                        build_stub_response(
                            "https://foo.com/robots.txt",
                            StatusCode::OK,
                            Default::default(),
                            Default::default(),
                        ),
                        build_stub_response(
                            "https://foo.com/css/style.css",
                            StatusCode::OK,
                            build_headers("text/css"),
                            b"a { background: url(../images/bar.png); }".to_vec(),
                        ),
                        build_stub_response(
                            "https://foo.com/images/bar.png",
                            StatusCode::OK,
                            build_headers("image/png"),
                            Default::default(),
                        ),
                    ]
                    .into_iter()
                    .collect(),
                ),
                "https://foo.com/css/style.css",
            )
            .await
            .unwrap();

            assert_eq!(
                collect_metrics(&mut documents).await,
                (Metrics::new(2, 0), Metrics::new(1, 0))
            );
        }

        #[tokio::test]
        async fn validate_import() {
            let mut documents = validate(
                StubHttpClient::new(
                    [
                        build_stub_response(
                            "https://foo.com/robots.txt",
                            StatusCode::OK,
                            Default::default(),
                            Default::default(),
                        ),
                        build_stub_response(
                            "https://foo.com",
                            StatusCode::OK,
                            build_headers("text/css"),
                            br#"@import "bar.css";"#.to_vec(),
                        ),
                        build_stub_response(
                            "https://foo.com/bar.css",
                            StatusCode::OK,
                            build_headers("text/css"),
                            Default::default(),
                        ),
                    ]
                    .into_iter()
                    .collect(),
                ),
                "https://foo.com",
            )
            .await
            .unwrap();

            assert_eq!(
                collect_metrics(&mut documents).await,
                (Metrics::new(3, 0), Metrics::new(1, 0))
            );
        }

        #[tokio::test]
        async fn validate_stylesheet_link() {
            let mut documents = validate(
                StubHttpClient::new(
                    [
                        build_stub_response(
                            "https://foo.com/robots.txt",
                            StatusCode::OK,
                            Default::default(),
                            Default::default(),
                        ),
                        build_stub_response(
                            "https://foo.com",
                            StatusCode::OK,
                            build_headers("text/html"),
                            br#"<link rel="stylesheet" href="style.css"/>"#.to_vec(),
                        ),
                        build_stub_response(
                            "https://foo.com/style.css",
                            StatusCode::OK,
                            build_headers("text/css"),
                            br#"@import "extra.css"; a { background: url(bar.png); }"#.to_vec(),
                        ),
                        build_stub_response(
                            "https://foo.com/extra.css",
                            StatusCode::OK,
                            build_headers("text/css"),
                            Default::default(),
                        ),
                        build_stub_response(
                            "https://foo.com/bar.png",
                            StatusCode::OK,
                            build_headers("image/png"),
                            Default::default(),
                        ),
                    ]
                    .into_iter()
                    .collect(),
                ),
                "https://foo.com",
            )
            .await
            .unwrap();

            assert_eq!(
                collect_metrics(&mut documents).await,
                (Metrics::new(4, 0), Metrics::new(3, 0))
            );
        }

        #[tokio::test]
        async fn validate_stylesheet_link_without_content_type() {
            let mut documents = validate(
                StubHttpClient::new(
                    [
                        build_stub_response(
                            "https://foo.com/robots.txt",
                            StatusCode::OK,
                            Default::default(),
                            Default::default(),
                        ),
                        build_stub_response(
                            "https://foo.com",
                            StatusCode::OK,
                            build_headers("text/html"),
                            br#"<link rel="stylesheet" href="style.css"/>"#.to_vec(),
                        ),
                        build_stub_response(
                            "https://foo.com/style.css",
                            StatusCode::OK,
                            Default::default(),
                            b"a { background: url(bar.png); }".to_vec(),
                        ),
                        build_stub_response(
                            "https://foo.com/bar.png",
                            StatusCode::OK,
                            build_headers("image/png"),
                            Default::default(),
                        ),
                    ]
                    .into_iter()
                    .collect(),
                ),
                "https://foo.com",
            )
            .await
            .unwrap();

            assert_eq!(
                collect_metrics(&mut documents).await,
                (Metrics::new(3, 0), Metrics::new(2, 0))
            );
        }

        #[tokio::test]
        async fn validate_data_url() {
            let mut documents = validate(
                StubHttpClient::new(
                    [
                        build_stub_response(
                            "https://foo.com/robots.txt",
                            StatusCode::OK,
                            Default::default(),
                            Default::default(),
                        ),
                        build_stub_response(
                            "https://foo.com",
                            StatusCode::OK,
                            build_headers("text/css"),
                            br#"a { background: url("data:image/svg+xml,<svg xmlns='http://www.w3.org/2000/svg'/>"); }"#.to_vec(),
                        ),
                    ]
                    .into_iter()
                    .collect(),
                ),
                "https://foo.com",
            )
            .await
            .unwrap();

            assert_eq!(
                collect_metrics(&mut documents).await,
                (Metrics::new(3, 0), Metrics::new(1, 0))
            );
        }

        #[tokio::test]
        async fn report_syntax_error() {
            let mut documents = validate(
                StubHttpClient::new(
                    [
                        build_stub_response(
                            "https://foo.com/robots.txt",
                            StatusCode::OK,
                            Default::default(),
                            Default::default(),
                        ),
                        build_stub_response(
                            "https://foo.com",
                            StatusCode::OK,
                            build_headers("text/css"),
                            b"@unknown-rule { x } a { background: url(bar.png); }".to_vec(),
                        ),
                        build_stub_response(
                            "https://foo.com/bar.png",
                            StatusCode::OK,
                            build_headers("image/png"),
                            Default::default(),
                        ),
                    ]
                    .into_iter()
                    .collect(),
                ),
                "https://foo.com",
            )
            .await
            .unwrap();

            assert_eq!(
                collect_errors(&mut documents).await,
                ["invalid CSS: Unknown at rule: @unknown-rule at 1:14".into()].into()
            );
        }

        #[tokio::test]
        async fn report_syntax_error_and_link_results_in_element_outputs() {
            let mut documents = validate(
                StubHttpClient::new(
                    [
                        build_stub_response(
                            "https://foo.com/robots.txt",
                            StatusCode::OK,
                            Default::default(),
                            Default::default(),
                        ),
                        build_stub_response(
                            "https://foo.com",
                            StatusCode::OK,
                            build_headers("text/css"),
                            concat!(
                                r#"@import "bar.css"; "#,
                                "@unknown-rule { x } ",
                                "a { background: url(baz.png); }"
                            )
                            .as_bytes()
                            .to_vec(),
                        ),
                        build_stub_response(
                            "https://foo.com/bar.css",
                            StatusCode::OK,
                            build_headers("text/css"),
                            Default::default(),
                        ),
                        build_stub_response(
                            "https://foo.com/baz.png",
                            StatusCode::OK,
                            build_headers("image/png"),
                            Default::default(),
                        ),
                    ]
                    .into_iter()
                    .collect(),
                ),
                "https://foo.com",
            )
            .await
            .unwrap();

            let mut elements = vec![];

            while let Some(document) = documents.next().await {
                for element in document.unwrap().elements() {
                    elements.push((
                        element.element().name().to_string(),
                        element.element().attributes().to_vec(),
                        element.results().filter(|result| result.is_ok()).count(),
                        element
                            .results()
                            .filter_map(|result| result.as_ref().err().map(ToString::to_string))
                            .collect::<Vec<_>>(),
                    ));
                }
            }

            assert_eq!(
                elements,
                vec![
                    (
                        "#document".into(),
                        vec![],
                        0,
                        vec!["invalid CSS: Unknown at rule: @unknown-rule at 1:33".into()]
                    ),
                    (
                        "@import".into(),
                        vec![("url".into(), "bar.css".into())],
                        1,
                        vec![]
                    ),
                    (
                        "url".into(),
                        vec![("url".into(), "baz.png".into())],
                        1,
                        vec![]
                    ),
                ]
            );
        }

        #[tokio::test]
        async fn report_utf8_error() {
            let mut documents = validate(
                StubHttpClient::new(
                    [
                        build_stub_response(
                            "https://foo.com/robots.txt",
                            StatusCode::OK,
                            Default::default(),
                            Default::default(),
                        ),
                        build_stub_response(
                            "https://foo.com",
                            StatusCode::OK,
                            build_headers("text/css"),
                            b"/* caf\xe9 */ a { background: url(bar.png); }".to_vec(),
                        ),
                    ]
                    .into_iter()
                    .collect(),
                ),
                "https://foo.com",
            )
            .await
            .unwrap();

            assert_eq!(
                collect_errors(&mut documents).await,
                ["invalid utf-8 sequence of 1 bytes from index 6".into()].into()
            );
        }

        #[tokio::test]
        async fn report_invalid_content_type_for_stylesheet() {
            let mut documents = validate(
                StubHttpClient::new(
                    [
                        build_stub_response(
                            "https://foo.com/robots.txt",
                            StatusCode::OK,
                            Default::default(),
                            Default::default(),
                        ),
                        build_stub_response(
                            "https://foo.com",
                            StatusCode::OK,
                            build_headers("text/html"),
                            br#"<link rel="stylesheet" href="style.css"/>"#.to_vec(),
                        ),
                        build_stub_response(
                            "https://foo.com/style.css",
                            StatusCode::OK,
                            build_headers("text/plain"),
                            Default::default(),
                        ),
                    ]
                    .into_iter()
                    .collect(),
                ),
                "https://foo.com",
            )
            .await
            .unwrap();

            assert_eq!(
                collect_metrics(&mut documents).await,
                (Metrics::new(1, 1), Metrics::new(0, 1))
            );
        }

        #[tokio::test]
        async fn report_invalid_content_type_for_import() {
            let mut documents = validate(
                StubHttpClient::new(
                    [
                        build_stub_response(
                            "https://foo.com/robots.txt",
                            StatusCode::OK,
                            Default::default(),
                            Default::default(),
                        ),
                        build_stub_response(
                            "https://foo.com",
                            StatusCode::OK,
                            build_headers("text/css"),
                            br#"@import "bar.css";"#.to_vec(),
                        ),
                        build_stub_response(
                            "https://foo.com/bar.css",
                            StatusCode::OK,
                            build_headers("text/plain"),
                            Default::default(),
                        ),
                    ]
                    .into_iter()
                    .collect(),
                ),
                "https://foo.com",
            )
            .await
            .unwrap();

            assert_eq!(
                collect_metrics(&mut documents).await,
                (Metrics::new(1, 1), Metrics::new(0, 1))
            );
        }

        #[tokio::test]
        async fn report_missing_url() {
            let mut documents = validate(
                StubHttpClient::new(
                    [
                        build_stub_response(
                            "https://foo.com/robots.txt",
                            StatusCode::OK,
                            Default::default(),
                            Default::default(),
                        ),
                        build_stub_response(
                            "https://foo.com",
                            StatusCode::OK,
                            build_headers("text/css"),
                            b"a { background: url(bar.png); }".to_vec(),
                        ),
                        build_stub_response(
                            "https://foo.com/bar.png",
                            StatusCode::NOT_FOUND,
                            build_headers("image/png"),
                            Default::default(),
                        ),
                    ]
                    .into_iter()
                    .collect(),
                ),
                "https://foo.com",
            )
            .await
            .unwrap();

            assert_eq!(
                collect_metrics(&mut documents).await,
                (Metrics::new(1, 1), Metrics::new(0, 1))
            );
        }

        #[tokio::test]
        async fn report_file_url() {
            let mut documents = validate(
                StubHttpClient::new(
                    [
                        build_stub_response(
                            "https://foo.com/robots.txt",
                            StatusCode::OK,
                            Default::default(),
                            Default::default(),
                        ),
                        build_stub_response(
                            "https://foo.com",
                            StatusCode::OK,
                            build_headers("text/css"),
                            b"a { background: url(file:///foo/bar.png); }".to_vec(),
                        ),
                    ]
                    .into_iter()
                    .collect(),
                ),
                "https://foo.com",
            )
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [
                    (
                        "https://foo.com/".into(),
                        vec![Err("invalid scheme \"file\"".into())]
                    ),
                    ("https://foo.com/robots.txt".into(), vec![]),
                ]
            );
        }
    }

    mod sitemap {
        use super::*;
        use crate::http_client::HttpClientError;
        use pretty_assertions::assert_eq;

        async fn validate_sitemap(content_type: &'static str) {
            let html_headers = HeaderMap::from_iter([(
                HeaderName::from_static("content-type"),
                HeaderValue::from_static("text/html"),
            )]);

            let mut documents = validate(
                StubHttpClient::new(
                    [
                        build_stub_response(
                            "https://foo.com/robots.txt",
                            StatusCode::OK,
                            Default::default(),
                            Default::default(),
                        ),
                        build_stub_response(
                            "https://foo.com",
                            StatusCode::OK,
                            html_headers.clone(),
                            r#"<link rel="sitemap" href="https://foo.com/sitemap.xml"/>"#
                                .as_bytes()
                                .to_vec(),
                        ),
                        build_stub_response(
                            "https://foo.com/sitemap.xml",
                            StatusCode::OK,
                            HeaderMap::from_iter([(
                                HeaderName::from_static("content-type"),
                                HeaderValue::from_static(content_type),
                            )]),
                            r#"
                            <urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">
                                <url>
                                    <loc>https://foo.com/</loc>
                                    <lastmod>1970-01-01</lastmod>
                                    <changefreq>daily</changefreq>
                                    <priority>1</priority>
                                </url>
                                <url>
                                    <loc>https://foo.com/bar</loc>
                                    <lastmod>1970-01-01</lastmod>
                                    <changefreq>daily</changefreq>
                                    <priority>1</priority>
                                </url>
                            </urlset>
                            "#
                            .as_bytes()
                            .to_vec(),
                        ),
                        build_stub_response(
                            "https://foo.com/bar",
                            StatusCode::OK,
                            html_headers.clone(),
                            Default::default(),
                        ),
                    ]
                    .into_iter()
                    .collect(),
                ),
                "https://foo.com",
            )
            .await
            .unwrap();

            assert_eq!(
                collect_metrics(&mut documents).await,
                (Metrics::new(4, 0), Metrics::new(3, 0))
            );
        }

        #[tokio::test]
        async fn validate_sitemap_in_text_xml() {
            validate_sitemap("text/xml").await;
        }

        #[tokio::test]
        async fn validate_sitemap_in_application_xml() {
            validate_sitemap("application/xml").await;
        }

        async fn validate_sitemap_index(content_type: &'static str) {
            let html_headers = HeaderMap::from_iter([(
                HeaderName::from_static("content-type"),
                HeaderValue::from_static("text/html"),
            )]);

            let mut documents = validate(
                StubHttpClient::new(
                    [
                        build_stub_response(
                            "https://foo.com/robots.txt",
                            StatusCode::OK,
                            Default::default(),
                            Default::default(),
                        ),
                        build_stub_response(
                            "https://foo.com",
                            StatusCode::OK,
                            html_headers.clone(),
                            r#"<link rel="sitemap" href="https://foo.com/sitemap-index.xml"/>"#
                                .as_bytes()
                                .to_vec(),
                        ),
                        build_stub_response(
                            "https://foo.com/sitemap-index.xml",
                            StatusCode::OK,
                            HeaderMap::from_iter([(
                                HeaderName::from_static("content-type"),
                                HeaderValue::from_static(content_type),
                            )]),
                            r#"
                        <sitemapindex xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">
                            <sitemap>
                                <loc>https://foo.com/sitemap-0.xml</loc>
                                <lastmod>1970-01-01T00:00:00+00:00</lastmod>
                            </sitemap>
                        </sitemapindex>
                        "#
                            .as_bytes()
                            .to_vec(),
                        ),
                        build_stub_response(
                            "https://foo.com/sitemap-0.xml",
                            StatusCode::OK,
                            HeaderMap::from_iter([(
                                HeaderName::from_static("content-type"),
                                HeaderValue::from_static(content_type),
                            )]),
                            r#"
                        <urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">
                            <url>
                                <loc>https://foo.com/</loc>
                                <lastmod>1970-01-01</lastmod>
                                <changefreq>daily</changefreq>
                                <priority>1</priority>
                            </url>
                            <url>
                                <loc>https://foo.com/bar</loc>
                                <lastmod>1970-01-01</lastmod>
                                <changefreq>daily</changefreq>
                                <priority>1</priority>
                            </url>
                        </urlset>
                        "#
                            .as_bytes()
                            .to_vec(),
                        ),
                        build_stub_response(
                            "https://foo.com/bar",
                            StatusCode::OK,
                            html_headers.clone(),
                            Default::default(),
                        ),
                    ]
                    .into_iter()
                    .collect(),
                ),
                "https://foo.com",
            )
            .await
            .unwrap();

            assert_eq!(
                collect_metrics(&mut documents).await,
                (Metrics::new(5, 0), Metrics::new(4, 0))
            );
        }

        #[tokio::test]
        async fn report_malformed_sitemap_as_error() {
            let mut documents = validate(
                StubHttpClient::new(
                    [
                        build_stub_response(
                            "https://foo.com/robots.txt",
                            StatusCode::OK,
                            Default::default(),
                            Default::default(),
                        ),
                        build_stub_response(
                            "https://foo.com",
                            StatusCode::OK,
                            HeaderMap::from_iter([(
                                HeaderName::from_static("content-type"),
                                HeaderValue::from_static("text/html"),
                            )]),
                            r#"<link rel="sitemap" href="https://foo.com/sitemap.xml"/>"#
                                .as_bytes()
                                .to_vec(),
                        ),
                        build_stub_response(
                            "https://foo.com/sitemap.xml",
                            StatusCode::OK,
                            HeaderMap::from_iter([(
                                HeaderName::from_static("content-type"),
                                HeaderValue::from_static("application/xml"),
                            )]),
                            r#"<urlset><url><loc>https://foo.com/bar</loc></wrong></urlset>"#
                                .as_bytes()
                                .to_vec(),
                        ),
                    ]
                    .into_iter()
                    .collect(),
                ),
                "https://foo.com",
            )
            .await
            .unwrap();

            assert_eq!(
                collect_metrics(&mut documents).await,
                (Metrics::new(2, 1), Metrics::new(1, 1))
            );
        }

        #[tokio::test]
        async fn validate_file_url_in_sitemap() {
            let mut documents = validate(
                StubHttpClient::new(
                    [
                        build_stub_response(
                            "https://foo.com/robots.txt",
                            StatusCode::OK,
                            Default::default(),
                            Default::default(),
                        ),
                        build_stub_response(
                            "https://foo.com",
                            StatusCode::OK,
                            HeaderMap::from_iter([(
                                HeaderName::from_static("content-type"),
                                HeaderValue::from_static("text/html"),
                            )]),
                            r#"<link rel="sitemap" href="https://foo.com/sitemap.xml"/>"#
                                .as_bytes()
                                .to_vec(),
                        ),
                        build_stub_response(
                            "https://foo.com/sitemap.xml",
                            StatusCode::OK,
                            HeaderMap::from_iter([(
                                HeaderName::from_static("content-type"),
                                HeaderValue::from_static("application/xml"),
                            )]),
                            r#"<urlset><url><loc>file:///foo/bar.md</loc></url></urlset>"#
                                .as_bytes()
                                .to_vec(),
                        ),
                        (
                            "file:///robots.txt".into(),
                            Err(HttpClientError::Http("foo".into())),
                        ),
                    ]
                    .into_iter()
                    .collect(),
                ),
                "https://foo.com",
            )
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [
                    ("https://foo.com/".into(), vec![Ok(())]),
                    ("https://foo.com/robots.txt".into(), vec![]),
                    (
                        "https://foo.com/sitemap.xml".into(),
                        vec![Err("foo".into())]
                    ),
                ]
            );
        }

        #[tokio::test]
        async fn validate_sitemap_index_in_text_xml() {
            validate_sitemap_index("text/xml").await;
        }

        #[tokio::test]
        async fn validate_sitemap_index_in_application_xml() {
            validate_sitemap_index("application/xml").await;
        }
    }

    mod svg {
        use super::*;
        use pretty_assertions::assert_eq;

        #[tokio::test]
        async fn validate_svg_site() {
            let mut documents = validate(
                StubHttpClient::new(
                    [
                        build_stub_response(
                            "https://foo.com/robots.txt",
                            StatusCode::OK,
                            Default::default(),
                            Default::default(),
                        ),
                        build_stub_response(
                            "https://foo.com",
                            StatusCode::OK,
                            HeaderMap::from_iter([(
                                HeaderName::from_static("content-type"),
                                HeaderValue::from_static("image/svg+xml"),
                            )]),
                            indoc!(
                                r#"
                                <svg xmlns="http://www.w3.org/2000/svg">
                                    <a href="https://foo.com/bar"><rect /></a>
                                </svg>
                                "#
                            )
                            .as_bytes()
                            .to_vec(),
                        ),
                        build_stub_response(
                            "https://foo.com/bar",
                            StatusCode::OK,
                            HeaderMap::from_iter([(
                                HeaderName::from_static("content-type"),
                                HeaderValue::from_static("text/html"),
                            )]),
                            Default::default(),
                        ),
                    ]
                    .into_iter()
                    .collect(),
                ),
                "https://foo.com",
            )
            .await
            .unwrap();

            assert_eq!(
                collect_metrics(&mut documents).await,
                (Metrics::new(3, 0), Metrics::new(1, 0))
            );
        }

        #[tokio::test]
        async fn validate_links_in_svg() {
            let html_headers = HeaderMap::from_iter([(
                HeaderName::from_static("content-type"),
                HeaderValue::from_static("text/html"),
            )]);
            let mut documents = validate(
                StubHttpClient::new(
                    [
                        build_stub_response(
                            "https://foo.com/robots.txt",
                            StatusCode::OK,
                            Default::default(),
                            Default::default(),
                        ),
                        build_stub_response(
                            "https://foo.com",
                            StatusCode::OK,
                            html_headers.clone(),
                            r#"<a href="https://foo.com/foo.svg"/>"#.as_bytes().to_vec(),
                        ),
                        build_stub_response(
                            "https://foo.com/foo.svg",
                            StatusCode::OK,
                            HeaderMap::from_iter([(
                                HeaderName::from_static("content-type"),
                                HeaderValue::from_static("image/svg+xml"),
                            )]),
                            indoc!(
                                r#"
                                <svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink">
                                    <a href="/bar"><rect /></a>
                                    <image xlink:href="/baz.png" />
                                </svg>
                                "#
                            )
                            .as_bytes()
                            .to_vec(),
                        ),
                        build_stub_response(
                            "https://foo.com/bar",
                            StatusCode::OK,
                            html_headers,
                            Default::default(),
                        ),
                        build_stub_response(
                            "https://foo.com/baz.png",
                            StatusCode::OK,
                            HeaderMap::from_iter([(
                                HeaderName::from_static("content-type"),
                                HeaderValue::from_static("image/png"),
                            )]),
                            Default::default(),
                        ),
                    ]
                    .into_iter()
                    .collect(),
                ),
                "https://foo.com",
            )
            .await
            .unwrap();

            assert_eq!(
                collect_metrics(&mut documents).await,
                (Metrics::new(4, 0), Metrics::new(3, 0))
            );
        }

        #[tokio::test]
        async fn validate_file_link_in_svg() {
            let mut documents = validate(
                StubHttpClient::new(
                    [
                        build_stub_response(
                            "https://foo.com/robots.txt",
                            StatusCode::OK,
                            Default::default(),
                            Default::default(),
                        ),
                        build_stub_response(
                            "https://foo.com",
                            StatusCode::OK,
                            HeaderMap::from_iter([(
                                HeaderName::from_static("content-type"),
                                HeaderValue::from_static("image/svg+xml"),
                            )]),
                            indoc!(
                                r#"
                                <svg xmlns="http://www.w3.org/2000/svg">
                                    <a href="file:///foo/bar.md"><rect /></a>
                                </svg>
                                "#
                            )
                            .as_bytes()
                            .to_vec(),
                        ),
                    ]
                    .into_iter()
                    .collect(),
                ),
                "https://foo.com",
            )
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [
                    (
                        "https://foo.com/".into(),
                        vec![Err("invalid scheme \"file\"".into())]
                    ),
                    ("https://foo.com/robots.txt".into(), vec![]),
                ]
            );
        }

        #[tokio::test]
        async fn validate_fragment_for_svg() {
            let mut documents = validate(
                StubHttpClient::new(
                    [
                        build_stub_response(
                            "https://foo.com/robots.txt",
                            StatusCode::OK,
                            Default::default(),
                            Default::default(),
                        ),
                        build_stub_response(
                            "https://foo.com",
                            StatusCode::OK,
                            HeaderMap::from_iter([(
                                HeaderName::from_static("content-type"),
                                HeaderValue::from_static("text/html"),
                            )]),
                            r#"<a href="https://foo.com/sprite.svg#icon"/>"#.as_bytes().to_vec(),
                        ),
                        build_stub_response(
                            "https://foo.com/sprite.svg",
                            StatusCode::OK,
                            HeaderMap::from_iter([(
                                HeaderName::from_static("content-type"),
                                HeaderValue::from_static("image/svg+xml"),
                            )]),
                            indoc!(
                                r#"
                                <svg xmlns="http://www.w3.org/2000/svg">
                                    <symbol id="icon" />
                                </svg>
                                "#
                            )
                            .as_bytes()
                            .to_vec(),
                        ),
                    ]
                    .into_iter()
                    .collect(),
                ),
                "https://foo.com",
            )
            .await
            .unwrap();

            assert_eq!(
                collect_metrics(&mut documents).await,
                (Metrics::new(3, 0), Metrics::new(1, 0))
            );
        }

        #[tokio::test]
        async fn validate_xml_id_fragment_for_svg() {
            let mut documents = validate(
                StubHttpClient::new(
                    [
                        build_stub_response(
                            "https://foo.com/robots.txt",
                            StatusCode::OK,
                            Default::default(),
                            Default::default(),
                        ),
                        build_stub_response(
                            "https://foo.com",
                            StatusCode::OK,
                            HeaderMap::from_iter([(
                                HeaderName::from_static("content-type"),
                                HeaderValue::from_static("text/html"),
                            )]),
                            r#"<a href="https://foo.com/sprite.svg#icon"/>"#.as_bytes().to_vec(),
                        ),
                        build_stub_response(
                            "https://foo.com/sprite.svg",
                            StatusCode::OK,
                            HeaderMap::from_iter([(
                                HeaderName::from_static("content-type"),
                                HeaderValue::from_static("image/svg+xml"),
                            )]),
                            indoc!(
                                r#"
                                <svg xmlns="http://www.w3.org/2000/svg">
                                    <symbol xml:id="icon" />
                                </svg>
                                "#
                            )
                            .as_bytes()
                            .to_vec(),
                        ),
                    ]
                    .into_iter()
                    .collect(),
                ),
                "https://foo.com",
            )
            .await
            .unwrap();

            assert_eq!(
                collect_metrics(&mut documents).await,
                (Metrics::new(3, 0), Metrics::new(1, 0))
            );
        }

        #[tokio::test]
        async fn validate_missing_fragment_for_svg() {
            let mut documents = validate(
                StubHttpClient::new(
                    [
                        build_stub_response(
                            "https://foo.com/robots.txt",
                            StatusCode::OK,
                            Default::default(),
                            Default::default(),
                        ),
                        build_stub_response(
                            "https://foo.com",
                            StatusCode::OK,
                            HeaderMap::from_iter([(
                                HeaderName::from_static("content-type"),
                                HeaderValue::from_static("text/html"),
                            )]),
                            r#"<a href="https://foo.com/sprite.svg#foo"/>"#.as_bytes().to_vec(),
                        ),
                        build_stub_response(
                            "https://foo.com/sprite.svg",
                            StatusCode::OK,
                            HeaderMap::from_iter([(
                                HeaderName::from_static("content-type"),
                                HeaderValue::from_static("image/svg+xml"),
                            )]),
                            indoc!(
                                r#"
                                <svg xmlns="http://www.w3.org/2000/svg">
                                    <symbol id="icon" />
                                </svg>
                                "#
                            )
                            .as_bytes()
                            .to_vec(),
                        ),
                    ]
                    .into_iter()
                    .collect(),
                ),
                "https://foo.com",
            )
            .await
            .unwrap();

            assert_eq!(
                collect_metrics(&mut documents).await,
                (Metrics::new(1, 1), Metrics::new(0, 1))
            );
        }

        #[tokio::test]
        async fn validate_valid_svg_content() {
            let mut documents = validate_svg_content(
                StubHttpClient::new(
                    [
                        build_stub_response(
                            "https://foo.com/robots.txt",
                            StatusCode::OK,
                            Default::default(),
                            Default::default(),
                        ),
                        build_stub_response(
                            "https://foo.com",
                            StatusCode::OK,
                            HeaderMap::from_iter([(
                                HeaderName::from_static("content-type"),
                                HeaderValue::from_static("image/svg+xml"),
                            )]),
                            indoc!(
                                r#"
                                <svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 10 10" role="img" aria-label="picture">
                                    <title>foo</title>
                                    <circle cx="1" cy="1" r="1" />
                                </svg>
                                "#
                            )
                            .as_bytes()
                            .to_vec(),
                        ),
                    ]
                    .into_iter()
                    .collect(),
                ),
                "https://foo.com",
            )
            .await
            .unwrap();

            assert_eq!(
                collect_metrics(&mut documents).await,
                (Metrics::new(2, 0), Metrics::new(0, 0))
            );
        }

        #[tokio::test]
        async fn validate_invalid_svg_content() {
            let mut documents = validate_svg_content(
                StubHttpClient::new(
                    [
                        build_stub_response(
                            "https://foo.com/robots.txt",
                            StatusCode::OK,
                            Default::default(),
                            Default::default(),
                        ),
                        build_stub_response(
                            "https://foo.com",
                            StatusCode::OK,
                            HeaderMap::from_iter([(
                                HeaderName::from_static("content-type"),
                                HeaderValue::from_static("image/svg+xml"),
                            )]),
                            indoc!(
                                r#"
                                <svg xmlns="http://www.w3.org/2000/svg">
                                    <circle foo="bar" />
                                    <linearGradient><stop /></linearGradient>
                                    <invalid />
                                </svg>
                                "#
                            )
                            .as_bytes()
                            .to_vec(),
                        ),
                    ]
                    .into_iter()
                    .collect(),
                ),
                "https://foo.com",
            )
            .await
            .unwrap();

            assert_eq!(
                collect_errors(&mut documents).await,
                [
                    "invalid attributes: foo (not allowed)".into(),
                    "invalid children: invalid (not allowed)".into(),
                    "unknown tag \"invalid\"".into(),
                ]
                .into()
            );
        }

        #[tokio::test]
        async fn validate_invalid_html_element_in_svg_content() {
            let mut documents = validate_svg_content(
                StubHttpClient::new(
                    [
                        build_stub_response(
                            "https://foo.com/robots.txt",
                            StatusCode::OK,
                            Default::default(),
                            Default::default(),
                        ),
                        build_stub_response(
                            "https://foo.com",
                            StatusCode::OK,
                            HeaderMap::from_iter([(
                                HeaderName::from_static("content-type"),
                                HeaderValue::from_static("image/svg+xml"),
                            )]),
                            concat!(
                                r#"<svg xmlns="http://www.w3.org/2000/svg">"#,
                                "<p>foo</p>",
                                r#"<circle foo="bar" />"#,
                                "</svg>"
                            )
                            .as_bytes()
                            .to_vec(),
                        ),
                    ]
                    .into_iter()
                    .collect(),
                ),
                "https://foo.com",
            )
            .await
            .unwrap();

            assert_eq!(
                collect_errors(&mut documents).await,
                [
                    "invalid attributes: foo (not allowed)".into(),
                    "invalid children: p (not allowed)".into(),
                ]
                .into()
            );
        }

        #[tokio::test]
        async fn validate_invalid_svg_syntax() {
            let mut documents = validate_svg_content(
                StubHttpClient::new(
                    [
                        build_stub_response(
                            "https://foo.com/robots.txt",
                            StatusCode::OK,
                            Default::default(),
                            Default::default(),
                        ),
                        build_stub_response(
                            "https://foo.com",
                            StatusCode::OK,
                            HeaderMap::from_iter([(
                                HeaderName::from_static("content-type"),
                                HeaderValue::from_static("image/svg+xml"),
                            )]),
                            concat!(
                                r#"<svg xmlns="http://www.w3.org/2000/svg"></svg>"#,
                                r#"<svg id="two"></svg>"#
                            )
                            .as_bytes()
                            .to_vec(),
                        ),
                    ]
                    .into_iter()
                    .collect(),
                ),
                "https://foo.com",
            )
            .await
            .unwrap();

            assert_eq!(
                collect_errors(&mut documents).await,
                ["invalid XML: Unexpected element in end phase".into()].into()
            );
        }

        #[tokio::test]
        async fn validate_empty_svg_document() {
            let mut documents = validate_svg_content(
                StubHttpClient::new(
                    [
                        build_stub_response(
                            "https://foo.com/robots.txt",
                            StatusCode::OK,
                            Default::default(),
                            Default::default(),
                        ),
                        build_stub_response(
                            "https://foo.com",
                            StatusCode::OK,
                            HeaderMap::from_iter([(
                                HeaderName::from_static("content-type"),
                                HeaderValue::from_static("image/svg+xml"),
                            )]),
                            vec![],
                        ),
                    ]
                    .into_iter()
                    .collect(),
                ),
                "https://foo.com",
            )
            .await
            .unwrap();

            assert_eq!(
                collect_errors(&mut documents).await,
                ["invalid XML: Unexpected EOF in start phase".into()].into()
            );
        }

        #[tokio::test]
        async fn validate_invalid_svg_namespace() {
            let mut documents = validate_svg_content(
                StubHttpClient::new(
                    [
                        build_stub_response(
                            "https://foo.com/robots.txt",
                            StatusCode::OK,
                            Default::default(),
                            Default::default(),
                        ),
                        build_stub_response(
                            "https://foo.com",
                            StatusCode::OK,
                            HeaderMap::from_iter([(
                                HeaderName::from_static("content-type"),
                                HeaderValue::from_static("image/svg+xml"),
                            )]),
                            r#"<svg><circle r="1" /></svg>"#.as_bytes().to_vec(),
                        ),
                    ]
                    .into_iter()
                    .collect(),
                ),
                "https://foo.com",
            )
            .await
            .unwrap();

            assert_eq!(
                collect_errors(&mut documents).await,
                ["namespace expected http://www.w3.org/2000/svg but got none".into()].into()
            );
        }

        #[tokio::test]
        async fn validate_invalid_svg_namespace_of_ignored_element() {
            let mut documents = validate_with_site(
                StubHttpClient::new(
                    [
                        build_stub_response(
                            "https://foo.com/robots.txt",
                            StatusCode::OK,
                            Default::default(),
                            Default::default(),
                        ),
                        build_stub_response(
                            "https://foo.com",
                            StatusCode::OK,
                            HeaderMap::from_iter([(
                                HeaderName::from_static("content-type"),
                                HeaderValue::from_static("image/svg+xml"),
                            )]),
                            r#"<svg><circle r="1" /></svg>"#.as_bytes().to_vec(),
                        ),
                    ]
                    .into_iter()
                    .collect(),
                ),
                "https://foo.com",
                SiteConfig::default().set_validation(crate::ValidationConfig::default().set_svg(
                    Some(MarkupConfig::new(
                        vec![],
                        vec![Regex::new("^svg$").unwrap()],
                    )),
                )),
            )
            .await
            .unwrap();

            assert_eq!(collect_errors(&mut documents).await, BTreeSet::new());
        }

        #[tokio::test]
        async fn validate_invalid_svg_root_element() {
            let mut documents = validate_svg_content(
                StubHttpClient::new(
                    [
                        build_stub_response(
                            "https://foo.com/robots.txt",
                            StatusCode::OK,
                            Default::default(),
                            Default::default(),
                        ),
                        build_stub_response(
                            "https://foo.com",
                            StatusCode::OK,
                            HeaderMap::from_iter([(
                                HeaderName::from_static("content-type"),
                                HeaderValue::from_static("image/svg+xml"),
                            )]),
                            r#"<circle xmlns="http://www.w3.org/2000/svg" r="1" />"#
                                .as_bytes()
                                .to_vec(),
                        ),
                    ]
                    .into_iter()
                    .collect(),
                ),
                "https://foo.com",
            )
            .await
            .unwrap();

            assert_eq!(
                collect_errors(&mut documents).await,
                ["root element expected svg but got circle".into()].into()
            );
        }

        #[tokio::test]
        async fn validate_invalid_svg_root_element_of_ignored_element() {
            let mut documents = validate_with_site(
                StubHttpClient::new(
                    [
                        build_stub_response(
                            "https://foo.com/robots.txt",
                            StatusCode::OK,
                            Default::default(),
                            Default::default(),
                        ),
                        build_stub_response(
                            "https://foo.com",
                            StatusCode::OK,
                            HeaderMap::from_iter([(
                                HeaderName::from_static("content-type"),
                                HeaderValue::from_static("image/svg+xml"),
                            )]),
                            r#"<circle xmlns="http://www.w3.org/2000/svg" r="1" />"#
                                .as_bytes()
                                .to_vec(),
                        ),
                    ]
                    .into_iter()
                    .collect(),
                ),
                "https://foo.com",
                SiteConfig::default().set_validation(crate::ValidationConfig::default().set_svg(
                    Some(MarkupConfig::new(
                        vec![],
                        vec![Regex::new("^circle$").unwrap()],
                    )),
                )),
            )
            .await
            .unwrap();

            assert_eq!(collect_errors(&mut documents).await, BTreeSet::new());
        }

        #[tokio::test]
        async fn validate_invalid_svg_namespace_and_root_element() {
            let mut documents = validate_svg_content(
                StubHttpClient::new(
                    [
                        build_stub_response(
                            "https://foo.com/robots.txt",
                            StatusCode::OK,
                            Default::default(),
                            Default::default(),
                        ),
                        build_stub_response(
                            "https://foo.com",
                            StatusCode::OK,
                            HeaderMap::from_iter([(
                                HeaderName::from_static("content-type"),
                                HeaderValue::from_static("image/svg+xml"),
                            )]),
                            r#"<circle r="1" />"#.as_bytes().to_vec(),
                        ),
                    ]
                    .into_iter()
                    .collect(),
                ),
                "https://foo.com",
            )
            .await
            .unwrap();

            assert_eq!(
                collect_errors(&mut documents).await,
                [
                    "namespace expected http://www.w3.org/2000/svg but got none".into(),
                    "root element expected svg but got circle".into(),
                ]
                .into()
            );
        }

        #[tokio::test]
        async fn report_root_and_markup_errors_in_single_element_output() {
            let mut documents = validate_svg_content(
                StubHttpClient::new(
                    [
                        build_stub_response(
                            "https://foo.com/robots.txt",
                            StatusCode::OK,
                            Default::default(),
                            Default::default(),
                        ),
                        build_stub_response(
                            "https://foo.com",
                            StatusCode::OK,
                            HeaderMap::from_iter([(
                                HeaderName::from_static("content-type"),
                                HeaderValue::from_static("image/svg+xml"),
                            )]),
                            r#"<circle r="1" foo="bar" />"#.as_bytes().to_vec(),
                        ),
                    ]
                    .into_iter()
                    .collect(),
                ),
                "https://foo.com",
            )
            .await
            .unwrap();

            let mut elements = vec![];

            while let Some(document) = documents.next().await {
                for element in document.unwrap().elements() {
                    elements.push((
                        element.element().name().to_string(),
                        element
                            .results()
                            .filter_map(|result| result.as_ref().err().map(ToString::to_string))
                            .collect::<Vec<_>>(),
                    ));
                }
            }

            assert_eq!(
                elements,
                vec![(
                    "circle".into(),
                    vec![
                        "namespace expected http://www.w3.org/2000/svg but got none".into(),
                        "root element expected svg but got circle".into(),
                        "invalid attributes: foo (not allowed)".into(),
                    ]
                )]
            );
        }

        #[tokio::test]
        async fn report_root_errors_and_link_result_in_single_element_output() {
            let mut documents = validate_svg_content(
                StubHttpClient::new(
                    [
                        build_stub_response(
                            "https://foo.com/robots.txt",
                            StatusCode::OK,
                            Default::default(),
                            Default::default(),
                        ),
                        build_stub_response(
                            "https://foo.com",
                            StatusCode::OK,
                            HeaderMap::from_iter([(
                                HeaderName::from_static("content-type"),
                                HeaderValue::from_static("image/svg+xml"),
                            )]),
                            r#"<image href="https://foo.com/bar" />"#.as_bytes().to_vec(),
                        ),
                        build_stub_response(
                            "https://foo.com/bar",
                            StatusCode::OK,
                            Default::default(),
                            Default::default(),
                        ),
                    ]
                    .into_iter()
                    .collect(),
                ),
                "https://foo.com",
            )
            .await
            .unwrap();

            let mut elements = vec![];

            while let Some(document) = documents.next().await {
                for element in document.unwrap().elements() {
                    elements.push((
                        element.element().name().to_string(),
                        element.element().attributes().to_vec(),
                        element.results().filter(|result| result.is_ok()).count(),
                        element
                            .results()
                            .filter_map(|result| result.as_ref().err().map(ToString::to_string))
                            .collect::<Vec<_>>(),
                    ));
                }
            }

            assert_eq!(
                elements,
                vec![(
                    "image".into(),
                    vec![("href".into(), "https://foo.com/bar".into())],
                    1,
                    vec![
                        "namespace expected http://www.w3.org/2000/svg but got none".into(),
                        "root element expected svg but got image".into(),
                    ]
                )]
            );
        }

        #[test]
        fn validate_svg_document_type() {
            assert_eq!(
                WebValidator::validate_document_type(
                    &Response::new(
                        Url::parse("https://foo.com/foo.svg").unwrap(),
                        StatusCode::OK,
                        HeaderMap::from_iter([(
                            HeaderName::from_static("content-type"),
                            HeaderValue::from_static("image/svg+xml"),
                        )]),
                        Default::default(),
                        Default::default(),
                    ),
                    Some(DocumentType::Svg),
                )
                .unwrap(),
                Some(DocumentType::Svg)
            );
        }

        #[test]
        fn report_invalid_content_type_for_svg() {
            assert!(matches!(
                WebValidator::validate_document_type(
                    &Response::new(
                        Url::parse("https://foo.com/foo.svg").unwrap(),
                        StatusCode::OK,
                        HeaderMap::from_iter([(
                            HeaderName::from_static("content-type"),
                            HeaderValue::from_static("text/html"),
                        )]),
                        Default::default(),
                        Default::default(),
                    ),
                    Some(DocumentType::Svg),
                ),
                Err(ItemError::ContentTypeInvalid {
                    expected: "image/svg+xml",
                    ..
                })
            ));
        }
    }

    mod data {
        use super::*;
        use crate::http_client::{BareResponse, HttpClientError};
        use pretty_assertions::assert_eq;

        fn build_page_response(body: &str) -> (String, Result<BareResponse, HttpClientError>) {
            build_stub_response(
                "https://foo.com",
                StatusCode::OK,
                HeaderMap::from_iter([(
                    HeaderName::from_static("content-type"),
                    HeaderValue::from_static("text/html"),
                )]),
                body.as_bytes().to_vec(),
            )
        }

        #[tokio::test]
        async fn validate_data_svg() {
            let mut documents = validate(
                StubHttpClient::new(
                    [
                        build_stub_response(
                            "https://foo.com/robots.txt",
                            StatusCode::OK,
                            Default::default(),
                            Default::default(),
                        ),
                        build_page_response(
                            r#"<a href="data:image/svg+xml,<svg xmlns='http://www.w3.org/2000/svg'/>"/>"#,
                        ),
                    ]
                    .into_iter()
                    .collect(),
                ),
                "https://foo.com",
            )
            .await
            .unwrap();

            assert_eq!(
                collect_metrics(&mut documents).await,
                (Metrics::new(3, 0), Metrics::new(1, 0))
            );
        }

        #[tokio::test]
        async fn validate_base64_data_svg() {
            let mut documents = validate(
                StubHttpClient::new(
                    [
                        build_stub_response(
                            "https://foo.com/robots.txt",
                            StatusCode::OK,
                            Default::default(),
                            Default::default(),
                        ),
                        build_page_response(
                            r#"<a href="data:image/svg+xml;base64,PHN2ZyB4bWxucz0iaHR0cDovL3d3dy53My5vcmcvMjAwMC9zdmciLz4="/>"#,
                        ),
                    ]
                    .into_iter()
                    .collect(),
                ),
                "https://foo.com",
            )
            .await
            .unwrap();

            assert_eq!(
                collect_metrics(&mut documents).await,
                (Metrics::new(3, 0), Metrics::new(1, 0))
            );
        }

        #[tokio::test]
        async fn validate_data_svg_with_media_type_parameter() {
            let mut documents = validate(
                StubHttpClient::new(
                    [
                        build_stub_response(
                            "https://foo.com/robots.txt",
                            StatusCode::OK,
                            Default::default(),
                            Default::default(),
                        ),
                        build_page_response(
                            r#"<a href="data:image/svg+xml;charset=utf-8,<svg xmlns='http://www.w3.org/2000/svg'/>"/>"#,
                        ),
                    ]
                    .into_iter()
                    .collect(),
                ),
                "https://foo.com",
            )
            .await
            .unwrap();

            assert_eq!(
                collect_metrics(&mut documents).await,
                (Metrics::new(3, 0), Metrics::new(1, 0))
            );
        }

        #[tokio::test]
        async fn validate_data_svg_with_uppercase_media_type() {
            let mut documents = validate(
                StubHttpClient::new(
                    [
                        build_stub_response(
                            "https://foo.com/robots.txt",
                            StatusCode::OK,
                            Default::default(),
                            Default::default(),
                        ),
                        build_page_response(
                            r#"<a href="data:IMAGE/SVG+XML,<svg xmlns='http://www.w3.org/2000/svg'/>"/>"#,
                        ),
                    ]
                    .into_iter()
                    .collect(),
                ),
                "https://foo.com",
            )
            .await
            .unwrap();

            assert_eq!(
                collect_metrics(&mut documents).await,
                (Metrics::new(3, 0), Metrics::new(1, 0))
            );
        }

        #[tokio::test]
        async fn validate_data_svg_in_src_attribute() {
            let mut documents = validate(
                StubHttpClient::new(
                    [
                        build_stub_response(
                            "https://foo.com/robots.txt",
                            StatusCode::OK,
                            Default::default(),
                            Default::default(),
                        ),
                        build_page_response(
                            r#"<img src="data:image/svg+xml,<svg xmlns='http://www.w3.org/2000/svg'/>">"#,
                        ),
                    ]
                    .into_iter()
                    .collect(),
                ),
                "https://foo.com",
            )
            .await
            .unwrap();

            assert_eq!(
                collect_metrics(&mut documents).await,
                (Metrics::new(3, 0), Metrics::new(1, 0))
            );
        }

        #[tokio::test]
        async fn validate_data_svg_once() {
            let mut documents = validate(
                StubHttpClient::new(
                    [
                        build_stub_response(
                            "https://foo.com/robots.txt",
                            StatusCode::OK,
                            Default::default(),
                            Default::default(),
                        ),
                        build_page_response(concat!(
                            r#"<a href="data:image/svg+xml,<svg xmlns='http://www.w3.org/2000/svg'/>"/>"#,
                            r#"<a href="data:image/svg+xml,<svg xmlns='http://www.w3.org/2000/svg'/>"/>"#,
                        )),
                    ]
                    .into_iter()
                    .collect(),
                ),
                "https://foo.com",
            )
            .await
            .unwrap();

            assert_eq!(
                collect_metrics(&mut documents).await,
                (Metrics::new(3, 0), Metrics::new(2, 0))
            );
        }

        #[tokio::test]
        async fn validate_link_in_data_svg() {
            let mut documents = validate(
                StubHttpClient::new(
                    [
                        build_stub_response(
                            "https://foo.com/robots.txt",
                            StatusCode::OK,
                            Default::default(),
                            Default::default(),
                        ),
                        build_page_response(
                            r#"<a href="data:image/svg+xml,<svg xmlns='http://www.w3.org/2000/svg'><a href='https://foo.com/bar'/></svg>"/>"#,
                        ),
                        build_stub_response(
                            "https://foo.com/bar",
                            StatusCode::OK,
                            HeaderMap::from_iter([(
                                HeaderName::from_static("content-type"),
                                HeaderValue::from_static("text/html"),
                            )]),
                            Default::default(),
                        ),
                    ]
                    .into_iter()
                    .collect(),
                ),
                "https://foo.com",
            )
            .await
            .unwrap();

            assert_eq!(
                collect_metrics(&mut documents).await,
                (Metrics::new(4, 0), Metrics::new(2, 0))
            );
        }

        #[tokio::test]
        async fn validate_fragment_for_data_svg() {
            let mut documents = validate(
                StubHttpClient::new(
                    [
                        build_stub_response(
                            "https://foo.com/robots.txt",
                            StatusCode::OK,
                            Default::default(),
                            Default::default(),
                        ),
                        build_page_response(
                            r#"<a href="data:image/svg+xml,<svg xmlns='http://www.w3.org/2000/svg'><symbol id='icon'/></svg>#icon"/>"#,
                        ),
                    ]
                    .into_iter()
                    .collect(),
                ),
                "https://foo.com",
            )
            .await
            .unwrap();

            assert_eq!(
                collect_metrics(&mut documents).await,
                (Metrics::new(3, 0), Metrics::new(1, 0))
            );
        }

        #[tokio::test]
        async fn validate_fragment_in_data_svg() {
            let mut documents = validate(
                StubHttpClient::new(
                    [
                        build_stub_response(
                            "https://foo.com/robots.txt",
                            StatusCode::OK,
                            Default::default(),
                            Default::default(),
                        ),
                        build_page_response(
                            r#"<a href="data:image/svg+xml,<svg xmlns='http://www.w3.org/2000/svg'><a href='%23icon'/><symbol id='icon'/></svg>"/>"#,
                        ),
                    ]
                    .into_iter()
                    .collect(),
                ),
                "https://foo.com",
            )
            .await
            .unwrap();

            assert_eq!(
                collect_metrics(&mut documents).await,
                (Metrics::new(3, 0), Metrics::new(2, 0))
            );
        }

        #[tokio::test]
        async fn validate_valid_data_svg_content() {
            let mut documents = validate_svg_content(
                StubHttpClient::new(
                    [
                        build_stub_response(
                            "https://foo.com/robots.txt",
                            StatusCode::OK,
                            Default::default(),
                            Default::default(),
                        ),
                        build_page_response(
                            r#"<a href="data:image/svg+xml,<svg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 10 10' role='img' aria-label='picture'><title>foo</title><circle cx='1' cy='1' r='1'/></svg>"/>"#,
                        ),
                    ]
                    .into_iter()
                    .collect(),
                ),
                "https://foo.com",
            )
            .await
            .unwrap();

            assert_eq!(
                collect_metrics(&mut documents).await,
                (Metrics::new(3, 0), Metrics::new(1, 0))
            );
        }

        #[tokio::test]
        async fn validate_invalid_data_svg_content() {
            let mut documents = validate_svg_content(
                StubHttpClient::new(
                    [
                        build_stub_response(
                            "https://foo.com/robots.txt",
                            StatusCode::OK,
                            Default::default(),
                            Default::default(),
                        ),
                        build_page_response(
                            r#"<a href="data:image/svg+xml,<svg xmlns='http://www.w3.org/2000/svg'><foo/></svg>"/>"#,
                        ),
                    ]
                    .into_iter()
                    .collect(),
                ),
                "https://foo.com",
            )
            .await
            .unwrap();

            assert_eq!(
                collect_errors(&mut documents).await,
                [
                    "invalid children: foo (not allowed)".into(),
                    "unknown tag \"foo\"".into(),
                ]
                .into()
            );
        }

        #[tokio::test]
        async fn validate_ignored_element_in_data_svg() {
            let mut documents = validate_with_site(
                StubHttpClient::new(
                    [
                        build_stub_response(
                            "https://foo.com/robots.txt",
                            StatusCode::OK,
                            Default::default(),
                            Default::default(),
                        ),
                        build_page_response(
                            r#"<a href="data:image/svg+xml,<svg xmlns='http://www.w3.org/2000/svg'><foo/></svg>"/>"#,
                        ),
                    ]
                    .into_iter()
                    .collect(),
                ),
                "https://foo.com",
                SiteConfig::default().set_validation(
                    crate::ValidationConfig::default().set_svg(Some(MarkupConfig::new(
                        vec![],
                        vec![Regex::new("^foo$").unwrap()],
                    ))),
                ),
            )
            .await
            .unwrap();

            assert_eq!(
                collect_metrics(&mut documents).await,
                (Metrics::new(3, 0), Metrics::new(1, 0))
            );
        }

        #[tokio::test]
        async fn validate_invalid_nested_data_svg_content() {
            let mut documents = validate_svg_content(
                StubHttpClient::new(
                    [
                        build_stub_response(
                            "https://foo.com/robots.txt",
                            StatusCode::OK,
                            Default::default(),
                            Default::default(),
                        ),
                        build_page_response(concat!(
                            r#"<a href="data:image/svg+xml,<svg xmlns='http://www.w3.org/2000/svg'>"#,
                            "<image href='data:image/svg+xml;base64,",
                            "PHN2ZyB4bWxucz0iaHR0cDovL3d3dy53My5vcmcvMjAwMC9zdmciPjxmb28vPjwvc3ZnPg=='/>",
                            r#"</svg>"/>"#,
                        )),
                    ]
                    .into_iter()
                    .collect(),
                ),
                "https://foo.com",
            )
            .await
            .unwrap();

            assert_eq!(
                collect_errors(&mut documents).await,
                [
                    "invalid children: foo (not allowed)".into(),
                    "unknown tag \"foo\"".into(),
                ]
                .into()
            );
        }

        #[tokio::test]
        async fn validate_invalid_data_svg_syntax() {
            let mut documents = validate(
                StubHttpClient::new(
                    [
                        build_stub_response(
                            "https://foo.com/robots.txt",
                            StatusCode::OK,
                            Default::default(),
                            Default::default(),
                        ),
                        build_page_response(
                            r#"<a href="data:image/svg+xml,<svg xmlns='http://www.w3.org/2000/svg'/><svg/>"/>"#,
                        ),
                    ]
                    .into_iter()
                    .collect(),
                ),
                "https://foo.com",
            )
            .await
            .unwrap();

            assert_eq!(
                collect_errors(&mut documents).await,
                ["invalid XML: Unexpected element in end phase".into()].into()
            );
        }

        #[tokio::test]
        async fn validate_empty_data_svg() {
            let mut documents = validate(
                StubHttpClient::new(
                    [
                        build_stub_response(
                            "https://foo.com/robots.txt",
                            StatusCode::OK,
                            Default::default(),
                            Default::default(),
                        ),
                        build_page_response(r#"<a href="data:image/svg+xml,"/>"#),
                    ]
                    .into_iter()
                    .collect(),
                ),
                "https://foo.com",
            )
            .await
            .unwrap();

            assert_eq!(
                collect_errors(&mut documents).await,
                ["invalid XML: Unexpected EOF in start phase".into()].into()
            );
        }

        #[tokio::test]
        async fn validate_missing_fragment_for_data_svg() {
            let mut documents = validate(
                StubHttpClient::new(
                    [
                        build_stub_response(
                            "https://foo.com/robots.txt",
                            StatusCode::OK,
                            Default::default(),
                            Default::default(),
                        ),
                        build_page_response(
                            r#"<a href="data:image/svg+xml,<svg xmlns='http://www.w3.org/2000/svg'><symbol id='icon'/></svg>#foo"/>"#,
                        ),
                    ]
                    .into_iter()
                    .collect(),
                ),
                "https://foo.com",
            )
            .await
            .unwrap();

            assert_eq!(
                collect_metrics(&mut documents).await,
                (Metrics::new(1, 1), Metrics::new(0, 1))
            );
        }

        #[tokio::test]
        async fn validate_ignored_fragment_for_data_svg() {
            let mut documents = validate_with_site(
                StubHttpClient::new(
                    [
                        build_stub_response(
                            "https://foo.com/robots.txt",
                            StatusCode::OK,
                            Default::default(),
                            Default::default(),
                        ),
                        build_page_response(
                            r#"<a href="data:image/svg+xml,<svg xmlns='http://www.w3.org/2000/svg'/>#foo"/>"#,
                        ),
                    ]
                    .into_iter()
                    .collect(),
                ),
                "https://foo.com",
                SiteConfig::default().set_ignored_fragments(vec![Regex::new("^(?:foo)$").unwrap()]),
            )
            .await
            .unwrap();

            assert_eq!(
                collect_metrics(&mut documents).await,
                (Metrics::new(3, 0), Metrics::new(1, 0))
            );
        }

        #[tokio::test]
        async fn validate_ignored_fragment_for_data_svg_with_base_element() {
            let mut documents = validate_with_site(
                StubHttpClient::new(
                    [
                        build_stub_response(
                            "https://foo.com/robots.txt",
                            StatusCode::OK,
                            Default::default(),
                            Default::default(),
                        ),
                        build_page_response(
                            r#"<base href="https://bar.com/"><a href="data:image/svg+xml,<svg xmlns='http://www.w3.org/2000/svg'/>#foo"/>"#,
                        ),
                    ]
                    .into_iter()
                    .collect(),
                ),
                "https://foo.com",
                SiteConfig::default().set_ignored_fragments(vec![Regex::new("^(?:foo)$").unwrap()]),
            )
            .await
            .unwrap();

            assert_eq!(
                collect_metrics(&mut documents).await,
                (Metrics::new(3, 0), Metrics::new(1, 0))
            );
        }

        #[tokio::test]
        async fn validate_missing_fragment_with_unmatched_pattern_for_data_svg() {
            let mut documents = validate_with_site(
                StubHttpClient::new(
                    [
                        build_stub_response(
                            "https://foo.com/robots.txt",
                            StatusCode::OK,
                            Default::default(),
                            Default::default(),
                        ),
                        build_page_response(
                            r#"<a href="data:image/svg+xml,<svg xmlns='http://www.w3.org/2000/svg'/>#foo"/>"#,
                        ),
                    ]
                    .into_iter()
                    .collect(),
                ),
                "https://foo.com",
                SiteConfig::default()
                    .set_ignored_fragments(vec![Regex::new("^(?:bar)$").unwrap()]),
            )
            .await
            .unwrap();

            assert_eq!(
                collect_metrics(&mut documents).await,
                (Metrics::new(1, 1), Metrics::new(0, 1))
            );
        }

        #[tokio::test]
        async fn skip_non_svg_data_url() {
            let mut documents = validate(
                StubHttpClient::new(
                    [
                        build_stub_response(
                            "https://foo.com/robots.txt",
                            StatusCode::OK,
                            Default::default(),
                            Default::default(),
                        ),
                        build_page_response(r#"<a href="data:image/png;base64,a"/>"#),
                    ]
                    .into_iter()
                    .collect(),
                ),
                "https://foo.com",
            )
            .await
            .unwrap();

            assert_eq!(
                collect_metrics(&mut documents).await,
                (Metrics::new(2, 0), Metrics::new(1, 0))
            );
        }

        #[tokio::test]
        async fn skip_plain_text_data_url() {
            let mut documents = validate(
                StubHttpClient::new(
                    [
                        build_stub_response(
                            "https://foo.com/robots.txt",
                            StatusCode::OK,
                            Default::default(),
                            Default::default(),
                        ),
                        build_page_response(r#"<a href="data:text/plain,<svg"/>"#),
                    ]
                    .into_iter()
                    .collect(),
                ),
                "https://foo.com",
            )
            .await
            .unwrap();

            assert_eq!(
                collect_metrics(&mut documents).await,
                (Metrics::new(2, 0), Metrics::new(1, 0))
            );
        }

        #[tokio::test]
        async fn skip_ignored_data_link() {
            let url = Url::parse("https://foo.com").unwrap();
            let mut documents = WebValidator::new(
                HttpClient::new(
                    StubHttpClient::new(
                        [
                            build_stub_response(
                                "https://foo.com/robots.txt",
                                StatusCode::OK,
                                Default::default(),
                                Default::default(),
                            ),
                            build_page_response(r#"<a href="data:image/svg+xml"/>"#),
                        ]
                        .into_iter()
                        .collect(),
                    ),
                    StubTimer::new(),
                    Box::new(MokaCache::new(0)),
                ),
                StubFileSystem::new(Default::default()),
                DocumentParser::new(MokaCache::new(0)),
            )
            .validate(
                &Config::new(
                    vec![url.clone()],
                    Default::default(),
                    [(
                        url.host_str().unwrap_or_default().into(),
                        [(
                            "".into(),
                            SiteConfig::default()
                                .set_recursive(true)
                                .set_max_redirects(1 << 32)
                                .into(),
                        )]
                        .into(),
                    )]
                    .into(),
                )
                .set_ignored_links(vec![Regex::new("^data:").unwrap()]),
            )
            .await
            .unwrap();

            assert_eq!(
                collect_metrics(&mut documents).await,
                (Metrics::new(2, 0), Metrics::new(1, 0))
            );
        }

        #[tokio::test]
        async fn report_invalid_data_url() {
            let mut documents = validate(
                StubHttpClient::new(
                    [
                        build_stub_response(
                            "https://foo.com/robots.txt",
                            StatusCode::OK,
                            Default::default(),
                            Default::default(),
                        ),
                        build_page_response(r#"<a href="data:image/svg+xml"/>"#),
                    ]
                    .into_iter()
                    .collect(),
                ),
                "https://foo.com",
            )
            .await
            .unwrap();

            assert_eq!(
                collect_metrics(&mut documents).await,
                (Metrics::new(1, 1), Metrics::new(0, 1))
            );
        }

        #[tokio::test]
        async fn report_invalid_base64_data_svg() {
            let mut documents = validate(
                StubHttpClient::new(
                    [
                        build_stub_response(
                            "https://foo.com/robots.txt",
                            StatusCode::OK,
                            Default::default(),
                            Default::default(),
                        ),
                        build_page_response(r#"<a href="data:image/svg+xml;base64,a"/>"#),
                    ]
                    .into_iter()
                    .collect(),
                ),
                "https://foo.com",
            )
            .await
            .unwrap();

            assert_eq!(
                collect_metrics(&mut documents).await,
                (Metrics::new(1, 1), Metrics::new(0, 1))
            );
        }
    }

    mod file {
        use super::*;
        use crate::{
            ValidationConfig,
            file_system::OsFileSystem,
            http_client::{BareResponse, HttpClientError},
        };
        use pretty_assertions::assert_eq;
        use std::path::Path;
        use tempfile::tempdir;
        #[cfg(unix)]
        use tokio::fs::symlink;
        use tokio::fs::{canonicalize, create_dir_all, write};

        const ROOT: &str = "file:///foo/README.md";
        const HTML_ROOT: &str = "file:///foo/index.html";
        const SVG_ROOT: &str = "file:///foo/bar.svg";
        const CSS_ROOT: &str = "file:///foo/bar.css";

        async fn validate_files<T: Clone + Into<StubEntry>>(
            files: &[(&str, T)],
        ) -> Result<impl Stream<Item = Result<DocumentOutput, Error>> + use<T>, Error> {
            validate_files_with_root(ROOT, files).await
        }

        async fn validate_files_with_root<T: Clone + Into<StubEntry>>(
            root: &str,
            files: &[(&str, T)],
        ) -> Result<impl Stream<Item = Result<DocumentOutput, Error>> + use<T>, Error> {
            validate_files_with_config(
                StubHttpClient::new(Default::default()),
                files,
                Config::new(
                    vec![Url::parse(root).unwrap()],
                    Default::default(),
                    Default::default(),
                )
                .set_root_directory(Some("/foo".into())),
            )
            .await
        }

        async fn validate_files_with_config<
            C: BareHttpClient + 'static,
            T: Clone + Into<StubEntry>,
        >(
            client: C,
            files: &[(&str, T)],
            config: Config,
        ) -> Result<impl Stream<Item = Result<DocumentOutput, Error>> + use<C, T>, Error> {
            WebValidator::new(
                HttpClient::new(client, StubTimer::new(), Box::new(MokaCache::new(0))),
                StubFileSystem::new(
                    files
                        .iter()
                        .map(|(path, entry)| (path.into(), entry.clone().into()))
                        .collect(),
                ),
                DocumentParser::new(MokaCache::new(0)),
            )
            .validate(&config)
            .await
        }

        async fn validate_root_in_file_system(
            path: &Path,
            directory: &Path,
        ) -> Result<impl Stream<Item = Result<DocumentOutput, Error>> + use<>, Error> {
            WebValidator::new(
                HttpClient::new(
                    StubHttpClient::new(Default::default()),
                    StubTimer::new(),
                    Box::new(MokaCache::new(0)),
                ),
                OsFileSystem::new(),
                DocumentParser::new(MokaCache::new(0)),
            )
            .validate(
                &Config::new(
                    vec![Url::from_file_path(path).unwrap()],
                    Default::default(),
                    Default::default(),
                )
                .set_root_directory(Some(directory.into())),
            )
            .await
        }

        fn build_site_responses() -> [(String, Result<BareResponse, HttpClientError>); 2] {
            [
                build_stub_response(
                    "https://bar.com/robots.txt",
                    StatusCode::OK,
                    Default::default(),
                    Default::default(),
                ),
                build_stub_response(
                    "https://bar.com",
                    StatusCode::OK,
                    HeaderMap::from_iter([(
                        HeaderName::from_static("content-type"),
                        HeaderValue::from_static("text/html"),
                    )]),
                    Default::default(),
                ),
            ]
        }

        #[tokio::test]
        async fn validate_file() {
            let mut documents = validate_files(&[("/foo/README.md", "foo")]).await.unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [(ROOT.into(), vec![])]
            );
        }

        #[tokio::test]
        async fn validate_html_file() {
            let mut documents =
                validate_files_with_root(HTML_ROOT, &[("/foo/index.html", "<p>foo</p>")])
                    .await
                    .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [(HTML_ROOT.into(), vec![])]
            );
        }

        #[tokio::test]
        async fn validate_svg_file() {
            let mut documents = validate_files_with_root(
                SVG_ROOT,
                &[(
                    "/foo/bar.svg",
                    r#"<svg xmlns="http://www.w3.org/2000/svg"/>"#,
                )],
            )
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [(SVG_ROOT.into(), vec![])]
            );
        }

        #[tokio::test]
        async fn validate_css_file() {
            let mut documents =
                validate_files_with_root(CSS_ROOT, &[("/foo/bar.css", "p { color: red; }")])
                    .await
                    .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [(CSS_ROOT.into(), vec![])]
            );
        }

        #[tokio::test]
        async fn validate_link() {
            let mut documents =
                validate_files(&[("/foo/README.md", "[bar](bar.md)"), ("/foo/bar.md", "")])
                    .await
                    .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [
                    (ROOT.into(), vec![Ok(())]),
                    ("file:///foo/bar.md".into(), vec![]),
                ]
            );
        }

        #[tokio::test]
        async fn validate_link_in_html_file() {
            let mut documents = validate_files_with_root(
                HTML_ROOT,
                &[
                    ("/foo/index.html", r#"<a href="bar/baz.html"></a>"#),
                    ("/foo/bar/baz.html", r#"<a href="../qux.md"></a>"#),
                    ("/foo/qux.md", ""),
                ],
            )
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [
                    ("file:///foo/bar/baz.html".into(), vec![Ok(())]),
                    (HTML_ROOT.into(), vec![Ok(())]),
                    ("file:///foo/qux.md".into(), vec![]),
                ]
            );
        }

        #[tokio::test]
        async fn validate_link_in_svg_file() {
            let mut documents = validate_files(&[
                ("/foo/README.md", "![baz](bar/baz.svg)"),
                (
                    "/foo/bar/baz.svg",
                    r#"<svg xmlns="http://www.w3.org/2000/svg"><image href="../qux.png"/></svg>"#,
                ),
                ("/foo/qux.png", ""),
            ])
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [
                    (ROOT.into(), vec![Ok(())]),
                    ("file:///foo/bar/baz.svg".into(), vec![Ok(())]),
                ]
            );
        }

        #[tokio::test]
        async fn validate_link_in_css_file() {
            let mut documents = validate_files(&[
                ("/foo/README.md", "[baz](bar/baz.css)"),
                ("/foo/bar/baz.css", "p { background: url(../qux.png); }"),
                ("/foo/qux.png", ""),
            ])
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [
                    (ROOT.into(), vec![Ok(())]),
                    ("file:///foo/bar/baz.css".into(), vec![Ok(())]),
                ]
            );
        }

        #[tokio::test]
        async fn validate_import() {
            let mut documents = validate_files(&[
                ("/foo/README.md", "[bar](bar.css)"),
                ("/foo/bar.css", r#"@import "baz.css";"#),
                ("/foo/baz.css", ""),
            ])
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [
                    (ROOT.into(), vec![Ok(())]),
                    ("file:///foo/bar.css".into(), vec![Ok(())]),
                    ("file:///foo/baz.css".into(), vec![]),
                ]
            );
        }

        #[tokio::test]
        async fn validate_link_with_current_directory() {
            let mut documents =
                validate_files(&[("/foo/README.md", "[bar](./bar.md)"), ("/foo/bar.md", "")])
                    .await
                    .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [
                    (ROOT.into(), vec![Ok(())]),
                    ("file:///foo/bar.md".into(), vec![]),
                ]
            );
        }

        #[tokio::test]
        async fn validate_link_with_empty_segment() {
            let mut documents = validate_files(&[
                ("/foo/README.md", "[bar](bar.md) [bar](.//bar.md)"),
                ("/foo/bar.md", ""),
            ])
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [
                    (ROOT.into(), vec![Ok(()), Ok(())]),
                    ("file:///foo/bar.md".into(), vec![]),
                ]
            );
        }

        #[tokio::test]
        async fn validate_link_with_encoded_slash() {
            let mut documents = validate_files(&[
                ("/foo/README.md", "[bar](bar.md) [bar](.%2F/bar.md)"),
                ("/foo/bar.md", ""),
            ])
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [
                    (ROOT.into(), vec![Ok(()), Ok(())]),
                    ("file:///foo/bar.md".into(), vec![]),
                ]
            );
        }

        #[tokio::test]
        async fn validate_link_in_directory() {
            let mut documents = validate_files(&[
                ("/foo/README.md", "[baz](bar/baz.md)"),
                ("/foo/bar/baz.md", ""),
            ])
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [
                    (ROOT.into(), vec![Ok(())]),
                    ("file:///foo/bar/baz.md".into(), vec![]),
                ]
            );
        }

        #[tokio::test]
        async fn validate_link_in_parent_directory() {
            let mut documents = validate_files(&[
                ("/foo/README.md", "[baz](bar/baz.md)"),
                ("/foo/bar/baz.md", "[qux](../qux.md)"),
                ("/foo/qux.md", ""),
            ])
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [
                    (ROOT.into(), vec![Ok(())]),
                    ("file:///foo/bar/baz.md".into(), vec![Ok(())]),
                    ("file:///foo/qux.md".into(), vec![]),
                ]
            );
        }

        #[tokio::test]
        async fn validate_link_with_empty_segment_in_parent_directory() {
            let mut documents = validate_files(&[
                ("/foo/README.md", "[baz](bar/baz.md)"),
                ("/foo/bar/baz.md", "[qux](qux.md) [qux](..//bar/qux.md)"),
                ("/foo/bar/qux.md", ""),
            ])
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [
                    (ROOT.into(), vec![Ok(())]),
                    ("file:///foo/bar/baz.md".into(), vec![Ok(()), Ok(())]),
                    ("file:///foo/bar/qux.md".into(), vec![]),
                ]
            );
        }

        #[tokio::test]
        async fn validate_link_in_file_linked_with_empty_segment() {
            let mut documents = validate_files(&[
                ("/foo/README.md", "[baz](bar//baz.md)"),
                ("/foo/bar/baz.md", "[foo](../README.md)"),
            ])
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [
                    (ROOT.into(), vec![Ok(())]),
                    ("file:///foo/bar/baz.md".into(), vec![Ok(())]),
                ]
            );
        }

        #[tokio::test]
        async fn validate_link_relative_to_root_directory() {
            let mut documents = validate_files(&[
                ("/foo/README.md", "[baz](bar/baz.md)"),
                ("/foo/bar/baz.md", "[qux](/qux.md)"),
                ("/foo/qux.md", ""),
            ])
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [
                    (ROOT.into(), vec![Ok(())]),
                    ("file:///foo/bar/baz.md".into(), vec![Ok(())]),
                    ("file:///foo/qux.md".into(), vec![]),
                ]
            );
        }

        #[tokio::test]
        async fn validate_link_relative_to_root_directory_in_html_file() {
            let mut documents = validate_files_with_root(
                HTML_ROOT,
                &[
                    ("/foo/index.html", r#"<a href="bar/baz.html"></a>"#),
                    ("/foo/bar/baz.html", r#"<a href="/qux.html"></a>"#),
                    ("/foo/qux.html", ""),
                ],
            )
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [
                    ("file:///foo/bar/baz.html".into(), vec![Ok(())]),
                    (HTML_ROOT.into(), vec![Ok(())]),
                    ("file:///foo/qux.html".into(), vec![]),
                ]
            );
        }

        #[tokio::test]
        async fn validate_link_relative_to_root_directory_in_svg_file() {
            let mut documents = validate_files(&[
                ("/foo/README.md", "![baz](bar/baz.svg)"),
                (
                    "/foo/bar/baz.svg",
                    r#"<svg xmlns="http://www.w3.org/2000/svg"><image href="/qux.png"/></svg>"#,
                ),
                ("/foo/qux.png", ""),
            ])
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [
                    (ROOT.into(), vec![Ok(())]),
                    ("file:///foo/bar/baz.svg".into(), vec![Ok(())]),
                ]
            );
        }

        #[tokio::test]
        async fn validate_link_relative_to_root_directory_in_css_file() {
            let mut documents = validate_files(&[
                ("/foo/README.md", "[baz](bar/baz.css)"),
                ("/foo/bar/baz.css", "p { background: url(/qux.png); }"),
                ("/foo/qux.png", ""),
            ])
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [
                    (ROOT.into(), vec![Ok(())]),
                    ("file:///foo/bar/baz.css".into(), vec![Ok(())]),
                ]
            );
        }

        #[tokio::test]
        async fn validate_links_without_root_directory() {
            let mut documents = validate_files_with_config(
                StubHttpClient::new(Default::default()),
                &[
                    ("/foo/README.md", "[bar](/bar.md) [baz](../baz.md)"),
                    ("/bar.md", ""),
                    ("/baz.md", ""),
                ],
                Config::new(
                    vec![Url::parse(ROOT).unwrap()],
                    Default::default(),
                    Default::default(),
                ),
            )
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [
                    ("file:///bar.md".into(), vec![]),
                    ("file:///baz.md".into(), vec![]),
                    (ROOT.into(), vec![Ok(()), Ok(())]),
                ]
            );
        }

        #[tokio::test]
        async fn validate_link_to_root_directory() {
            let mut documents = validate_files(&[("/foo/README.md", "[foo](/) [foo](.)")])
                .await
                .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [(ROOT.into(), vec![Ok(()), Ok(())])]
            );
        }

        #[tokio::test]
        async fn validate_link_to_directory() {
            let mut documents = validate_files(&[
                ("/foo/README.md", "[bar](bar) [bar](bar/)"),
                ("/foo/bar/baz.md", "[qux](qux.md)"),
            ])
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [(ROOT.into(), vec![Ok(()), Ok(())])]
            );
        }

        #[tokio::test]
        async fn validate_link_to_directory_in_html_file() {
            let mut documents = validate_files_with_root(
                HTML_ROOT,
                &[
                    (
                        "/foo/index.html",
                        r#"<a href="bar"></a><a href="bar/"></a>"#,
                    ),
                    ("/foo/bar/index.html", r#"<a href="baz.html"></a>"#),
                ],
            )
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [(HTML_ROOT.into(), vec![Ok(()), Ok(())])]
            );
        }

        #[tokio::test]
        async fn validate_link_to_directory_with_readme() {
            let mut documents = validate_files(&[
                ("/foo/README.md", "[bar](bar) [bar](bar/)"),
                ("/foo/bar/README.md", ""),
            ])
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [
                    (ROOT.into(), vec![Ok(()), Ok(())]),
                    ("file:///foo/bar/README.md".into(), vec![]),
                ]
            );
        }

        #[tokio::test]
        async fn validate_link_to_directory_with_readme_in_html_file() {
            let mut documents = validate_files_with_root(
                HTML_ROOT,
                &[
                    (
                        "/foo/index.html",
                        r#"<a href="bar"></a><a href="bar/#baz"></a>"#,
                    ),
                    (
                        "/foo/bar/README.md",
                        indoc! {"
                            # Baz

                            [qux](qux.md)
                        "},
                    ),
                ],
            )
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [
                    (
                        "file:///foo/bar/README.md".into(),
                        vec![Err("file /foo/bar/qux.md not found".into())]
                    ),
                    (HTML_ROOT.into(), vec![Ok(()), Ok(())]),
                ]
            );
        }

        #[tokio::test]
        async fn validate_link_to_directory_with_readme_markdown() {
            let mut documents = validate_files(&[
                ("/foo/README.md", "[bar](bar/)"),
                ("/foo/bar/README.markdown", ""),
            ])
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [
                    (ROOT.into(), vec![Ok(())]),
                    ("file:///foo/bar/README.markdown".into(), vec![]),
                ]
            );
        }

        #[tokio::test]
        async fn validate_link_to_directory_with_multiple_readme_files() {
            let mut documents = validate_files(&[
                ("/foo/README.md", "[bar](bar/)"),
                ("/foo/bar/README.markdown", ""),
                ("/foo/bar/README.md", ""),
            ])
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [
                    (ROOT.into(), vec![Ok(())]),
                    ("file:///foo/bar/README.md".into(), vec![]),
                ]
            );
        }

        #[tokio::test]
        async fn validate_link_to_directory_with_readme_directory() {
            let mut documents = validate_files(&[
                ("/foo/README.md", "[bar](bar/)"),
                ("/foo/bar/README.md/baz.md", "[qux](qux.md)"),
            ])
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [(ROOT.into(), vec![Ok(())])]
            );
        }

        #[tokio::test]
        async fn validate_link_to_directory_with_other_readme_and_readme_markdown() {
            let mut documents = validate_files(&[
                ("/foo/README.md", "[bar](bar/)".into()),
                ("/foo/bar/README.md", StubEntry::Other),
                ("/foo/bar/README.markdown", "".into()),
            ])
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [
                    (ROOT.into(), vec![Ok(())]),
                    ("file:///foo/bar/README.markdown".into(), vec![]),
                ]
            );
        }

        #[tokio::test]
        async fn validate_links_to_directories_relative_to_root_directory() {
            let mut documents = validate_files_with_config(
                StubHttpClient::new(Default::default()),
                &[
                    ("/foo/bar.md", "[foo](/) [baz](/baz/)"),
                    ("/foo/README.md", ""),
                    ("/foo/baz/README.md", ""),
                ],
                Config::new(
                    vec![Url::parse("file:///foo/bar.md").unwrap()],
                    Default::default(),
                    Default::default(),
                )
                .set_root_directory(Some("/foo".into())),
            )
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [
                    ("file:///foo/README.md".into(), vec![]),
                    ("file:///foo/bar.md".into(), vec![Ok(()), Ok(())]),
                    ("file:///foo/baz/README.md".into(), vec![]),
                ]
            );
        }

        #[tokio::test]
        async fn validate_link_in_readme() {
            let mut documents = validate_files(&[
                ("/foo/README.md", "[bar](bar)"),
                ("/foo/bar/README.md", "[baz](baz.md) [qux](../qux.md)"),
                ("/foo/bar/baz.md", ""),
                ("/foo/qux.md", ""),
            ])
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [
                    (ROOT.into(), vec![Ok(())]),
                    ("file:///foo/bar/README.md".into(), vec![Ok(()), Ok(())]),
                    ("file:///foo/bar/baz.md".into(), vec![]),
                    ("file:///foo/qux.md".into(), vec![]),
                ]
            );
        }

        #[tokio::test]
        async fn validate_link_to_directory_with_markdown_extension() {
            let mut documents = validate_files(&[
                ("/foo/README.md", "[bar](bar.md)"),
                ("/foo/bar.md/baz.md", "[qux](qux.md)"),
            ])
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [(ROOT.into(), vec![Ok(())])]
            );
        }

        #[tokio::test]
        async fn validate_link_to_other_file() {
            let mut documents = validate_files(&[
                ("/foo/README.md", "[bar](bar.md)".into()),
                ("/foo/bar.md", StubEntry::Other),
            ])
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [(ROOT.into(), vec![Ok(())])]
            );
        }

        #[tokio::test]
        async fn validate_symbolic_link_in_root_directory() {
            let mut documents = validate_files(&[
                ("/foo/README.md", "[bar](bar.md)".into()),
                (
                    "/foo/bar.md",
                    StubEntry::SymbolicLink("/foo/baz/qux.md".into()),
                ),
                ("/foo/baz/qux.md", "[quux](quux.md)".into()),
            ])
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [
                    (ROOT.into(), vec![Ok(())]),
                    (
                        "file:///foo/baz/qux.md".into(),
                        vec![Err("file /foo/baz/quux.md not found".into())]
                    ),
                ]
            );
        }

        #[tokio::test]
        async fn validate_symbolic_link_to_file_in_parent_directory() {
            let mut documents = validate_files(&[
                (
                    "/foo/README.md",
                    "[baz](bar/baz.md) [foo](bar/index.md)".into(),
                ),
                ("/foo/bar/baz.md", "[foo](index.md)".into()),
                (
                    "/foo/bar/index.md",
                    StubEntry::SymbolicLink("../README.md".into()),
                ),
            ])
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [
                    (ROOT.into(), vec![Ok(()), Ok(())]),
                    ("file:///foo/bar/baz.md".into(), vec![Ok(())]),
                ]
            );
        }

        #[tokio::test]
        async fn validate_symbolic_links_to_ancestor_directory() {
            let mut documents = validate_files(&[
                (
                    "/foo/README.md",
                    "[foo](bar/README.md) [foo](baz/README.md)".into(),
                ),
                ("/foo/bar", StubEntry::SymbolicLink(".".into())),
                ("/foo/baz", StubEntry::SymbolicLink(".".into())),
            ])
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [(ROOT.into(), vec![Ok(()), Ok(())])]
            );
        }

        #[tokio::test]
        async fn validate_file_through_symbolic_link_once() {
            let mut documents = validate_files(&[
                ("/foo/README.md", "[bar](bar.md) [baz](baz.md)".into()),
                ("/foo/bar.md", StubEntry::SymbolicLink("baz.md".into())),
                ("/foo/baz.md", "".into()),
            ])
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [
                    (ROOT.into(), vec![Ok(()), Ok(())]),
                    ("file:///foo/baz.md".into(), vec![]),
                ]
            );
        }

        #[tokio::test]
        async fn validate_symbolic_link_to_directory_with_readme() {
            let mut documents = validate_files(&[
                ("/foo/README.md", "[bar](bar/)".into()),
                ("/foo/bar", StubEntry::SymbolicLink("baz".into())),
                ("/foo/baz/README.md", "[qux](qux.md)".into()),
                ("/foo/baz/qux.md", "".into()),
            ])
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [
                    (ROOT.into(), vec![Ok(())]),
                    ("file:///foo/baz/README.md".into(), vec![Ok(())]),
                    ("file:///foo/baz/qux.md".into(), vec![]),
                ]
            );
        }

        #[tokio::test]
        async fn validate_symbolic_link_to_readme_in_root_directory() {
            let mut documents = validate_files(&[
                ("/foo/README.md", "[bar](bar/)".into()),
                (
                    "/foo/bar/README.md",
                    StubEntry::SymbolicLink("../baz.md".into()),
                ),
                ("/foo/baz.md", "[qux](qux.md)".into()),
                ("/foo/qux.md", "".into()),
            ])
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [
                    (ROOT.into(), vec![Ok(())]),
                    ("file:///foo/baz.md".into(), vec![Ok(())]),
                    ("file:///foo/qux.md".into(), vec![]),
                ]
            );
        }

        #[tokio::test]
        async fn validate_symbolic_link_to_html_file_before_target() {
            let mut documents = validate_files(&[
                ("/foo/README.md", "[bar](bar.md) [baz](baz.html)".into()),
                ("/foo/bar.md", StubEntry::SymbolicLink("baz.html".into())),
                ("/foo/baz.html", "[qux](qux.md)".into()),
            ])
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [
                    (ROOT.into(), vec![Ok(()), Ok(())]),
                    ("file:///foo/baz.html".into(), vec![]),
                ]
            );
        }

        #[tokio::test]
        async fn validate_symbolic_link_to_html_file_after_target() {
            let mut documents = validate_files(&[
                ("/foo/README.md", "[baz](baz.html) [bar](bar.md)".into()),
                ("/foo/bar.md", StubEntry::SymbolicLink("baz.html".into())),
                ("/foo/baz.html", "[qux](qux.md)".into()),
            ])
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [
                    (ROOT.into(), vec![Ok(()), Ok(())]),
                    ("file:///foo/baz.html".into(), vec![]),
                ]
            );
        }

        #[tokio::test]
        async fn validate_link_to_text_file() {
            let mut documents = validate_files(&[
                ("/foo/README.md", "[bar](bar.txt)"),
                ("/foo/bar.txt", "[baz](baz.md)"),
            ])
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [(ROOT.into(), vec![Ok(())])]
            );
        }

        #[tokio::test]
        async fn validate_link_to_text_file_in_html_file() {
            let mut documents = validate_files_with_root(
                HTML_ROOT,
                &[
                    ("/foo/index.html", r#"<a href="bar.txt"></a>"#),
                    ("/foo/bar.txt", r#"<a href="baz.html"></a>"#),
                ],
            )
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [(HTML_ROOT.into(), vec![Ok(())])]
            );
        }

        #[tokio::test]
        async fn validate_stylesheet_links_to_text_file_and_directory() {
            let mut documents = validate_files_with_root(
                HTML_ROOT,
                &[
                    (
                        "/foo/index.html",
                        r#"<link rel="stylesheet" href="bar.txt"><link rel="stylesheet" href="baz">"#,
                    ),
                    ("/foo/bar.txt", ""),
                    ("/foo/baz/qux.css", ""),
                ],
            )
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [(HTML_ROOT.into(), vec![Ok(()), Ok(())])]
            );
        }

        #[tokio::test]
        async fn validate_link_with_markdown_extensions() {
            let mut documents = validate_files(&[
                ("/foo/README.md", "[bar](bar.markdown) [baz](baz.MD)"),
                ("/foo/bar.markdown", ""),
                ("/foo/baz.MD", ""),
            ])
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [
                    (ROOT.into(), vec![Ok(()), Ok(())]),
                    ("file:///foo/bar.markdown".into(), vec![]),
                    ("file:///foo/baz.MD".into(), vec![]),
                ]
            );
        }

        #[tokio::test]
        async fn validate_link_to_html_file() {
            let mut documents = validate_files(&[
                ("/foo/README.md", "[bar](bar.html) [baz](baz.htm)"),
                ("/foo/bar.html", ""),
                ("/foo/baz.htm", ""),
            ])
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [
                    (ROOT.into(), vec![Ok(()), Ok(())]),
                    ("file:///foo/bar.html".into(), vec![]),
                    ("file:///foo/baz.htm".into(), vec![]),
                ]
            );
        }

        #[tokio::test]
        async fn validate_link_to_svg_file() {
            let mut documents = validate_files(&[
                ("/foo/README.md", "![bar](bar.svg)"),
                (
                    "/foo/bar.svg",
                    r#"<svg xmlns="http://www.w3.org/2000/svg"/>"#,
                ),
            ])
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [
                    (ROOT.into(), vec![Ok(())]),
                    ("file:///foo/bar.svg".into(), vec![]),
                ]
            );
        }

        #[tokio::test]
        async fn validate_link_to_css_file() {
            let mut documents =
                validate_files(&[("/foo/README.md", "[bar](bar.css)"), ("/foo/bar.css", "")])
                    .await
                    .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [
                    (ROOT.into(), vec![Ok(())]),
                    ("file:///foo/bar.css".into(), vec![]),
                ]
            );
        }

        #[tokio::test]
        async fn validate_links_with_uppercase_extensions() {
            let mut documents = validate_files(&[
                (
                    "/foo/README.md",
                    "[bar](bar.HTML) [baz](baz.HTM) [qux](qux.SVG) [quux](quux.CSS)",
                ),
                ("/foo/bar.HTML", r#"<a href="README.md"></a>"#),
                ("/foo/baz.HTM", r#"<a href="README.md"></a>"#),
                (
                    "/foo/qux.SVG",
                    r#"<svg xmlns="http://www.w3.org/2000/svg"><a href="README.md"/></svg>"#,
                ),
                ("/foo/quux.CSS", "p { background: url(README.md); }"),
            ])
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [
                    (ROOT.into(), vec![Ok(()), Ok(()), Ok(()), Ok(())]),
                    ("file:///foo/bar.HTML".into(), vec![Ok(())]),
                    ("file:///foo/baz.HTM".into(), vec![Ok(())]),
                    ("file:///foo/quux.CSS".into(), vec![Ok(())]),
                    ("file:///foo/qux.SVG".into(), vec![Ok(())]),
                ]
            );
        }

        #[tokio::test]
        async fn validate_link_with_special_characters() {
            let mut documents = validate_files(&[
                ("/foo/README.md", "[bar](<bar baz.md>) [qux](qux%231.md)"),
                ("/foo/bar baz.md", ""),
                ("/foo/qux#1.md", ""),
            ])
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [
                    (ROOT.into(), vec![Ok(()), Ok(())]),
                    ("file:///foo/bar%20baz.md".into(), vec![]),
                    ("file:///foo/qux%231.md".into(), vec![]),
                ]
            );
        }

        #[tokio::test]
        async fn validate_link_with_query() {
            let mut documents = validate_files(&[
                ("/foo/README.md", "[bar](bar.md?baz=qux)"),
                ("/foo/bar.md", ""),
            ])
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [
                    (ROOT.into(), vec![Ok(())]),
                    ("file:///foo/bar.md".into(), vec![]),
                ]
            );
        }

        #[tokio::test]
        async fn validate_image() {
            let mut documents =
                validate_files(&[("/foo/README.md", "![bar](bar.png)"), ("/foo/bar.png", "")])
                    .await
                    .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [(ROOT.into(), vec![Ok(())])]
            );
        }

        #[tokio::test]
        async fn validate_image_in_html_file() {
            let mut documents = validate_files_with_root(
                HTML_ROOT,
                &[
                    (
                        "/foo/index.html",
                        r#"<img src="bar.svg" srcset="baz.png 2x">"#,
                    ),
                    (
                        "/foo/bar.svg",
                        r#"<svg xmlns="http://www.w3.org/2000/svg"/>"#,
                    ),
                    ("/foo/baz.png", ""),
                ],
            )
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [
                    ("file:///foo/bar.svg".into(), vec![]),
                    (HTML_ROOT.into(), vec![Ok(()), Ok(())]),
                ]
            );
        }

        #[tokio::test]
        async fn validate_stylesheet_link() {
            let mut documents = validate_files_with_root(
                HTML_ROOT,
                &[
                    (
                        "/foo/index.html",
                        r#"<link rel="stylesheet" href="bar.css">"#,
                    ),
                    ("/foo/bar.css", "p { background: url(baz.svg); }"),
                    (
                        "/foo/baz.svg",
                        r#"<svg xmlns="http://www.w3.org/2000/svg"/>"#,
                    ),
                ],
            )
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [
                    ("file:///foo/bar.css".into(), vec![Ok(())]),
                    ("file:///foo/baz.svg".into(), vec![]),
                    (HTML_ROOT.into(), vec![Ok(())]),
                ]
            );
        }

        #[tokio::test]
        async fn validate_base_element() {
            let mut documents = validate_files_with_root(
                HTML_ROOT,
                &[
                    (
                        "/foo/index.html",
                        r#"<base href="bar/"><a href="baz.html"></a><a href="/qux.html"></a>"#,
                    ),
                    ("/foo/bar/baz.html", ""),
                    ("/foo/qux.html", ""),
                ],
            )
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [
                    ("file:///foo/bar/baz.html".into(), vec![]),
                    (HTML_ROOT.into(), vec![Ok(()), Ok(())]),
                    ("file:///foo/qux.html".into(), vec![]),
                ]
            );
        }

        #[tokio::test]
        async fn validate_base_element_relative_to_root_directory() {
            let mut documents = validate_files_with_root(
                "file:///foo/bar/index.html",
                &[
                    (
                        "/foo/bar/index.html",
                        r#"<base href="/"><a href="baz.html"></a>"#,
                    ),
                    ("/foo/baz.html", ""),
                ],
            )
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [
                    ("file:///foo/bar/index.html".into(), vec![Ok(())]),
                    ("file:///foo/baz.html".into(), vec![]),
                ]
            );
        }

        #[tokio::test]
        async fn validate_reference_link() {
            let mut documents = validate_files(&[
                (
                    "/foo/README.md",
                    indoc! {"
                        [bar][baz]

                        [baz]: bar.md
                    "},
                ),
                ("/foo/bar.md", ""),
            ])
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [
                    (ROOT.into(), vec![Ok(())]),
                    ("file:///foo/bar.md".into(), vec![]),
                ]
            );
        }

        #[tokio::test]
        async fn validate_footnote() {
            let mut documents = validate_files(&[(
                "/foo/README.md",
                indoc! {"
                    foo[^1]

                    [^1]: bar
                "},
            )])
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [(ROOT.into(), vec![Ok(()), Ok(())])]
            );
        }

        #[tokio::test]
        async fn validate_html_elements() {
            let mut documents = validate_files(&[
                (
                    "/foo/README.md",
                    r#"<a href="bar.md"><img src="baz.png" srcset="qux.png 2x, quux.png 3x"></a>"#,
                ),
                ("/foo/bar.md", ""),
                ("/foo/baz.png", ""),
                ("/foo/qux.png", ""),
                ("/foo/quux.png", ""),
            ])
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [
                    (ROOT.into(), vec![Ok(()), Ok(()), Ok(()), Ok(())]),
                    ("file:///foo/bar.md".into(), vec![]),
                ]
            );
        }

        #[tokio::test]
        async fn validate_links_after_filtered_tags() {
            let mut documents = validate_files(&[
                (
                    "/foo/README.md",
                    indoc! {"
                        The <frameset> tag [bar](bar.md)

                        The <iframe> tag [bar](bar.md)

                        The <noembed> tag [bar](bar.md)

                        The <noframes> tag [bar](bar.md)

                        The <noscript> tag [bar](bar.md)

                        The <plaintext> tag [bar](bar.md)

                        The <script> tag [bar](bar.md)

                        The <style> tag [bar](bar.md)

                        The <template> tag [bar](bar.md)

                        The <textarea> tag [bar](bar.md)

                        The <title> tag [bar](bar.md)

                        The <xmp> tag [bar](bar.md)
                    "},
                ),
                ("/foo/bar.md", ""),
            ])
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [
                    (ROOT.into(), vec![Ok(()); 12]),
                    ("file:///foo/bar.md".into(), vec![]),
                ]
            );
        }

        #[tokio::test]
        async fn validate_link_after_leading_frameset_tag() {
            let mut documents = validate_files(&[
                (
                    "/foo/README.md",
                    indoc! {"
                        <frameset>

                        [bar](bar.md)
                    "},
                ),
                ("/foo/bar.md", ""),
            ])
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [
                    (ROOT.into(), vec![Ok(())]),
                    ("file:///foo/bar.md".into(), vec![]),
                ]
            );
        }

        #[tokio::test]
        async fn validate_fragment_for_heading() {
            let mut documents = validate_files(&[
                ("/foo/README.md", "[bar](bar.md#baz-qux)"),
                ("/foo/bar.md", "# Baz Qux"),
            ])
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [
                    (ROOT.into(), vec![Ok(())]),
                    ("file:///foo/bar.md".into(), vec![]),
                ]
            );
        }

        #[tokio::test]
        async fn validate_fragment_for_duplicate_heading() {
            let mut documents = validate_files(&[
                ("/foo/README.md", "[bar](bar.md#baz-1)"),
                (
                    "/foo/bar.md",
                    indoc! {"
                        # Baz

                        ## Baz
                    "},
                ),
            ])
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [
                    (ROOT.into(), vec![Ok(())]),
                    ("file:///foo/bar.md".into(), vec![]),
                ]
            );
        }

        #[tokio::test]
        async fn validate_fragment_for_html_heading() {
            let mut documents = validate_files(&[
                ("/foo/README.md", "[bar](bar.md#baz)"),
                ("/foo/bar.md", r#"<h1 align="center">Baz</h1>"#),
            ])
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [
                    (ROOT.into(), vec![Ok(())]),
                    ("file:///foo/bar.md".into(), vec![]),
                ]
            );
        }

        #[tokio::test]
        async fn validate_fragment_for_anchor_name() {
            let mut documents = validate_files(&[
                ("/foo/README.md", "[bar](bar.md#baz)"),
                ("/foo/bar.md", r#"<a name="baz"></a>"#),
            ])
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [
                    (ROOT.into(), vec![Ok(())]),
                    ("file:///foo/bar.md".into(), vec![]),
                ]
            );
        }

        #[tokio::test]
        async fn validate_fragment_for_element_id() {
            let mut documents = validate_files(&[
                ("/foo/README.md", "[bar](bar.md#baz)"),
                ("/foo/bar.md", r#"<p id="baz"></p>"#),
            ])
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [
                    (ROOT.into(), vec![Ok(())]),
                    ("file:///foo/bar.md".into(), vec![]),
                ]
            );
        }

        #[tokio::test]
        async fn validate_fragment_with_non_ascii_characters() {
            let mut documents = validate_files(&[
                (
                    "/foo/README.md",
                    "[bar](bar.md#日本語) [bar](bar.md#%E6%97%A5%E6%9C%AC%E8%AA%9E)",
                ),
                ("/foo/bar.md", "# 日本語"),
            ])
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [
                    (ROOT.into(), vec![Ok(()), Ok(())]),
                    ("file:///foo/bar.md".into(), vec![]),
                ]
            );
        }

        #[tokio::test]
        async fn validate_fragment_for_html_file() {
            let mut documents = validate_files(&[
                ("/foo/README.md", "[bar](bar.html#baz) [bar](bar.html#qux)"),
                ("/foo/bar.html", r#"<p id="baz"></p><a name="qux"></a>"#),
            ])
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [
                    (ROOT.into(), vec![Ok(()), Ok(())]),
                    ("file:///foo/bar.html".into(), vec![]),
                ]
            );
        }

        #[tokio::test]
        async fn validate_fragment_with_non_ascii_characters_for_html_file() {
            let mut documents = validate_files(&[
                ("/foo/README.md", "[bar](bar.html#日本語)"),
                ("/foo/bar.html", r#"<p id="日本語"></p>"#),
            ])
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [
                    (ROOT.into(), vec![Ok(())]),
                    ("file:///foo/bar.html".into(), vec![]),
                ]
            );
        }

        #[tokio::test]
        async fn validate_fragment_for_svg_file() {
            let mut documents = validate_files(&[
                ("/foo/README.md", "![bar](bar.svg#baz)"),
                (
                    "/foo/bar.svg",
                    r#"<svg xmlns="http://www.w3.org/2000/svg"><g id="baz"/></svg>"#,
                ),
            ])
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [
                    (ROOT.into(), vec![Ok(())]),
                    ("file:///foo/bar.svg".into(), vec![]),
                ]
            );
        }

        #[tokio::test]
        async fn validate_fragment_for_css_file() {
            let mut documents = validate_files(&[
                ("/foo/README.md", "[bar](bar.css#baz)"),
                ("/foo/bar.css", ""),
            ])
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [
                    (ROOT.into(), vec![Ok(())]),
                    ("file:///foo/bar.css".into(), vec![]),
                ]
            );
        }

        #[tokio::test]
        async fn validate_fragment_in_same_file() {
            let mut documents = validate_files(&[(
                "/foo/README.md",
                indoc! {"
                    # Foo

                    [foo](#foo)
                "},
            )])
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [(ROOT.into(), vec![Ok(())])]
            );
        }

        #[tokio::test]
        async fn validate_fragment_in_same_html_file() {
            let mut documents = validate_files_with_root(
                HTML_ROOT,
                &[(
                    "/foo/index.html",
                    r##"<a href="#foo"></a><p id="foo"></p>"##,
                )],
            )
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [(HTML_ROOT.into(), vec![Ok(())])]
            );
        }

        #[tokio::test]
        async fn validate_fragment_for_heading_in_readme() {
            let mut documents = validate_files(&[
                ("/foo/README.md", "[bar](bar#baz) [bar](bar/#baz)"),
                ("/foo/bar/README.md", "# Baz"),
            ])
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [
                    (ROOT.into(), vec![Ok(()), Ok(())]),
                    ("file:///foo/bar/README.md".into(), vec![]),
                ]
            );
        }

        #[tokio::test]
        async fn validate_fragment_for_directory_without_readme() {
            let mut documents = validate_files(&[
                ("/foo/README.md", "[bar](bar/#baz)"),
                ("/foo/bar/qux.md", ""),
            ])
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [(ROOT.into(), vec![Ok(())])]
            );
        }

        #[tokio::test]
        async fn validate_ignored_fragment() {
            let mut documents = validate_files_with_config(
                StubHttpClient::new(Default::default()),
                &[("/foo/README.md", "[bar](bar.md#baz)"), ("/foo/bar.md", "")],
                Config::new(
                    vec![Url::parse(ROOT).unwrap()],
                    SiteConfig::default()
                        .set_ignored_fragments(vec![Regex::new("^(?:baz)$").unwrap()])
                        .into(),
                    Default::default(),
                ),
            )
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [
                    (ROOT.into(), vec![Ok(())]),
                    ("file:///foo/bar.md".into(), vec![]),
                ]
            );
        }

        #[tokio::test]
        async fn validate_ignored_fragment_for_html_file() {
            let mut documents = validate_files_with_config(
                StubHttpClient::new(Default::default()),
                &[
                    ("/foo/README.md", "[bar](bar.html#baz)"),
                    ("/foo/bar.html", ""),
                ],
                Config::new(
                    vec![Url::parse(ROOT).unwrap()],
                    SiteConfig::default()
                        .set_ignored_fragments(vec![Regex::new("^(?:baz)$").unwrap()])
                        .into(),
                    Default::default(),
                ),
            )
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [
                    (ROOT.into(), vec![Ok(())]),
                    ("file:///foo/bar.html".into(), vec![]),
                ]
            );
        }

        #[tokio::test]
        async fn validate_ignored_fragment_in_symbolic_link() {
            let mut documents = validate_files_with_config(
                StubHttpClient::new(Default::default()),
                &[
                    ("/foo/README.md", "[bar](bar.md#qux)".into()),
                    ("/foo/bar.md", StubEntry::SymbolicLink("baz.md".into())),
                    ("/foo/baz.md", "".into()),
                ],
                Config::new(
                    vec![Url::parse(ROOT).unwrap()],
                    Default::default(),
                    [(
                        "".into(),
                        [(
                            "/foo/baz.md".into(),
                            SiteConfig::default()
                                .set_ignored_fragments(vec![Regex::new("^(?:qux)$").unwrap()])
                                .into(),
                        )]
                        .into(),
                    )]
                    .into(),
                ),
            )
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [
                    (ROOT.into(), vec![Ok(())]),
                    ("file:///foo/baz.md".into(), vec![]),
                ]
            );
        }

        #[tokio::test]
        async fn validate_ignored_fragment_for_site() {
            let mut documents = validate_files_with_config(
                StubHttpClient::new(Default::default()),
                &[
                    ("/foo/README.md", "[bar](bar.md#baz) [qux](qux.md#baz)"),
                    ("/foo/bar.md", ""),
                    ("/foo/qux.md", ""),
                ],
                Config::new(
                    vec![Url::parse(ROOT).unwrap()],
                    Default::default(),
                    [(
                        "".into(),
                        [(
                            "/foo/bar.md".into(),
                            SiteConfig::default()
                                .set_ignored_fragments(vec![Regex::new("^(?:baz)$").unwrap()])
                                .into(),
                        )]
                        .into(),
                    )]
                    .into(),
                ),
            )
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [
                    (
                        ROOT.into(),
                        vec![Ok(()), Err("element for #baz not found".into())]
                    ),
                    ("file:///foo/bar.md".into(), vec![]),
                ]
            );
        }

        #[tokio::test]
        async fn validate_files_recursively() {
            let mut documents = validate_files(&[
                ("/foo/README.md", "[bar](bar.md)"),
                ("/foo/bar.md", "[baz](baz.md)"),
                ("/foo/baz.md", "[qux](qux.md)"),
            ])
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [
                    (ROOT.into(), vec![Ok(())]),
                    ("file:///foo/bar.md".into(), vec![Ok(())]),
                    (
                        "file:///foo/baz.md".into(),
                        vec![Err("file /foo/qux.md not found".into())]
                    ),
                ]
            );
        }

        #[tokio::test]
        async fn validate_circular_links() {
            let mut documents = validate_files(&[
                ("/foo/README.md", "[bar](bar.md)"),
                ("/foo/bar.md", "[foo](README.md) [bar](bar.md)"),
            ])
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [
                    (ROOT.into(), vec![Ok(())]),
                    ("file:///foo/bar.md".into(), vec![Ok(()), Ok(())]),
                ]
            );
        }

        #[tokio::test]
        async fn validate_circular_links_across_file_types() {
            let mut documents = validate_files_with_root(
                HTML_ROOT,
                &[
                    (
                        "/foo/index.html",
                        r#"<a href="README.md"></a><img src="bar.svg">"#,
                    ),
                    ("/foo/README.md", "[foo](index.html) ![bar](bar.svg)"),
                    (
                        "/foo/bar.svg",
                        r#"<svg xmlns="http://www.w3.org/2000/svg"><a href="index.html"/></svg>"#,
                    ),
                ],
            )
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [
                    (ROOT.into(), vec![Ok(()), Ok(())]),
                    ("file:///foo/bar.svg".into(), vec![Ok(())]),
                    (HTML_ROOT.into(), vec![Ok(()), Ok(())]),
                ]
            );
        }

        #[tokio::test]
        async fn validate_file_once() {
            let mut documents = validate_files(&[
                (
                    "/foo/README.md",
                    "[bar](bar.md) [bar](./bar.md#baz) [bar](bar.md?qux)",
                ),
                ("/foo/bar.md", "# Baz"),
            ])
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [
                    (ROOT.into(), vec![Ok(()), Ok(()), Ok(())]),
                    ("file:///foo/bar.md".into(), vec![]),
                ]
            );
        }

        #[tokio::test]
        async fn validate_readme_through_directory_once() {
            let mut documents = validate_files(&[
                ("/foo/README.md", "[bar](bar/) [bar](bar/README.md#baz)"),
                ("/foo/bar/README.md", "# Baz"),
            ])
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [
                    (ROOT.into(), vec![Ok(()), Ok(())]),
                    ("file:///foo/bar/README.md".into(), vec![]),
                ]
            );
        }

        #[tokio::test]
        async fn validate_files_in_file_system() {
            let directory = tempdir().unwrap();
            let directory = canonicalize(directory.path()).await.unwrap();

            create_dir_all(directory.join("bar")).await.unwrap();
            write(directory.join("README.md"), "[baz](bar/baz.md)")
                .await
                .unwrap();
            write(
                directory.join("bar/baz.md"),
                "[foo](/README.md) [qux](qux.md)",
            )
            .await
            .unwrap();

            let mut documents =
                validate_root_in_file_system(&directory.join("README.md"), &directory)
                    .await
                    .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [
                    (
                        Url::from_file_path(directory.join("README.md"))
                            .unwrap()
                            .into(),
                        vec![Ok(())]
                    ),
                    (
                        Url::from_file_path(directory.join("bar/baz.md"))
                            .unwrap()
                            .into(),
                        vec![
                            Ok(()),
                            Err(format!(
                                "file {} not found",
                                directory.join("bar/qux.md").display()
                            ))
                        ]
                    ),
                ]
            );
        }

        #[tokio::test]
        async fn validate_directory_with_readme_in_file_system() {
            let directory = tempdir().unwrap();
            let directory = canonicalize(directory.path()).await.unwrap();

            create_dir_all(directory.join("bar")).await.unwrap();
            write(directory.join("README.md"), "[bar](bar/#bar)")
                .await
                .unwrap();
            write(
                directory.join("bar/README.markdown"),
                indoc! {"
                    # Bar

                    [baz](baz.md)
                "},
            )
            .await
            .unwrap();

            let mut documents = validate_root_in_file_system(&directory, &directory)
                .await
                .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [
                    (
                        Url::from_file_path(directory.join("README.md"))
                            .unwrap()
                            .into(),
                        vec![Ok(())]
                    ),
                    (
                        Url::from_file_path(directory.join("bar/README.markdown"))
                            .unwrap()
                            .into(),
                        vec![Err(format!(
                            "file {} not found",
                            directory.join("bar/baz.md").display()
                        ))]
                    ),
                ]
            );
        }

        #[tokio::test]
        async fn validate_files_of_different_types_in_file_system() {
            let directory = tempdir().unwrap();
            let directory = canonicalize(directory.path()).await.unwrap();

            create_dir_all(directory.join("bar")).await.unwrap();
            write(
                directory.join("index.html"),
                r#"<link rel="stylesheet" href="bar/baz.css"><a href="/README.md#foo"></a>"#,
            )
            .await
            .unwrap();
            write(
                directory.join("bar/baz.css"),
                "p { background: url(qux.svg); }",
            )
            .await
            .unwrap();
            write(
                directory.join("bar/qux.svg"),
                r#"<svg xmlns="http://www.w3.org/2000/svg"/>"#,
            )
            .await
            .unwrap();
            write(directory.join("README.md"), "# Foo").await.unwrap();

            let mut documents =
                validate_root_in_file_system(&directory.join("index.html"), &directory)
                    .await
                    .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [
                    (
                        Url::from_file_path(directory.join("README.md"))
                            .unwrap()
                            .into(),
                        vec![]
                    ),
                    (
                        Url::from_file_path(directory.join("bar/baz.css"))
                            .unwrap()
                            .into(),
                        vec![Ok(())]
                    ),
                    (
                        Url::from_file_path(directory.join("bar/qux.svg"))
                            .unwrap()
                            .into(),
                        vec![]
                    ),
                    (
                        Url::from_file_path(directory.join("index.html"))
                            .unwrap()
                            .into(),
                        vec![Ok(()), Ok(())]
                    ),
                ]
            );
        }

        #[cfg(unix)]
        #[tokio::test]
        async fn validate_symbolic_link_to_ancestor_directory_in_file_system() {
            let directory = tempdir().unwrap();
            let directory = canonicalize(directory.path()).await.unwrap();

            write(directory.join("README.md"), "[foo](bar/README.md)")
                .await
                .unwrap();
            symlink(".", directory.join("bar")).await.unwrap();

            let mut documents =
                validate_root_in_file_system(&directory.join("README.md"), &directory)
                    .await
                    .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [(
                    Url::from_file_path(directory.join("README.md"))
                        .unwrap()
                        .into(),
                    vec![Ok(())]
                )]
            );
        }

        #[tokio::test]
        async fn validate_web_link() {
            let mut documents = validate_files_with_config(
                StubHttpClient::new(build_site_responses().into()),
                &[(
                    "/foo/README.md",
                    "[bar](https://bar.com) <https://bar.com/>",
                )],
                Config::new(
                    vec![Url::parse(ROOT).unwrap()],
                    Default::default(),
                    Default::default(),
                ),
            )
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [(ROOT.into(), vec![Ok(()), Ok(())])]
            );
        }

        #[tokio::test]
        async fn validate_web_link_in_html_file() {
            let mut documents = validate_files_with_config(
                StubHttpClient::new(build_site_responses().into()),
                &[("/foo/index.html", r#"<a href="https://bar.com"></a>"#)],
                Config::new(
                    vec![Url::parse(HTML_ROOT).unwrap()],
                    Default::default(),
                    Default::default(),
                ),
            )
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [(HTML_ROOT.into(), vec![Ok(())])]
            );
        }

        #[tokio::test]
        async fn validate_base_element_with_web_url() {
            let mut documents = validate_files_with_config(
                StubHttpClient::new(build_site_responses().into()),
                &[(
                    "/foo/index.html",
                    r#"<base href="https://bar.com/"><a href="./"></a><a href="/"></a>"#,
                )],
                Config::new(
                    vec![Url::parse(HTML_ROOT).unwrap()],
                    Default::default(),
                    Default::default(),
                )
                .set_root_directory(Some("/foo".into())),
            )
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [(HTML_ROOT.into(), vec![Ok(()), Ok(())])]
            );
        }

        #[tokio::test]
        async fn validate_web_link_with_error() {
            let mut documents = validate_files_with_config(
                StubHttpClient::new(
                    [
                        build_stub_response(
                            "https://bar.com/robots.txt",
                            StatusCode::OK,
                            Default::default(),
                            Default::default(),
                        ),
                        build_stub_response(
                            "https://bar.com",
                            StatusCode::NOT_FOUND,
                            Default::default(),
                            Default::default(),
                        ),
                    ]
                    .into(),
                ),
                &[("/foo/README.md", "[bar](https://bar.com)")],
                Config::new(
                    vec![Url::parse(ROOT).unwrap()],
                    Default::default(),
                    Default::default(),
                ),
            )
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [(
                    ROOT.into(),
                    vec![Err("invalid status 404 Not Found".into())]
                )]
            );
        }

        #[tokio::test]
        async fn validate_remote_markdown_file() {
            let mut documents = validate(
                StubHttpClient::new(
                    [
                        build_stub_response(
                            "https://bar.com/robots.txt",
                            StatusCode::OK,
                            Default::default(),
                            Default::default(),
                        ),
                        build_stub_response(
                            "https://bar.com",
                            StatusCode::OK,
                            HeaderMap::from_iter([(
                                HeaderName::from_static("content-type"),
                                HeaderValue::from_static("text/markdown"),
                            )]),
                            b"[baz](baz.md)".to_vec(),
                        ),
                        build_stub_response(
                            "https://bar.com/baz.md",
                            StatusCode::NOT_FOUND,
                            Default::default(),
                            Default::default(),
                        ),
                    ]
                    .into_iter()
                    .collect(),
                ),
                "https://bar.com",
            )
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [
                    (
                        "https://bar.com/".into(),
                        vec![Err("invalid status 404 Not Found".into())]
                    ),
                    ("https://bar.com/robots.txt".into(), vec![]),
                ]
            );
        }

        #[tokio::test]
        async fn validate_remote_markdown_file_with_uppercase_media_type_and_charset() {
            let mut documents = validate(
                StubHttpClient::new(
                    [
                        build_stub_response(
                            "https://bar.com/robots.txt",
                            StatusCode::OK,
                            Default::default(),
                            Default::default(),
                        ),
                        build_stub_response(
                            "https://bar.com",
                            StatusCode::OK,
                            HeaderMap::from_iter([(
                                HeaderName::from_static("content-type"),
                                HeaderValue::from_static("Text/Markdown; charset=UTF-8"),
                            )]),
                            b"[baz](baz.md)".to_vec(),
                        ),
                        build_stub_response(
                            "https://bar.com/baz.md",
                            StatusCode::NOT_FOUND,
                            Default::default(),
                            Default::default(),
                        ),
                    ]
                    .into_iter()
                    .collect(),
                ),
                "https://bar.com",
            )
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [
                    (
                        "https://bar.com/".into(),
                        vec![Err("invalid status 404 Not Found".into())]
                    ),
                    ("https://bar.com/robots.txt".into(), vec![]),
                ]
            );
        }

        #[tokio::test]
        async fn validate_links_in_remote_markdown_file() {
            let url = Url::parse("https://bar.com/foo/bar.md").unwrap();
            let mut documents = validate_files_with_config(
                StubHttpClient::new(
                    [
                        build_stub_response(
                            "https://bar.com/robots.txt",
                            StatusCode::OK,
                            Default::default(),
                            Default::default(),
                        ),
                        build_stub_response(
                            url.as_str(),
                            StatusCode::OK,
                            HeaderMap::from_iter([(
                                HeaderName::from_static("content-type"),
                                HeaderValue::from_static("text/markdown"),
                            )]),
                            b"[baz](baz.md) [qux](/qux.md)".to_vec(),
                        ),
                        build_stub_response(
                            "https://bar.com/foo/baz.md",
                            StatusCode::OK,
                            HeaderMap::from_iter([(
                                HeaderName::from_static("content-type"),
                                HeaderValue::from_static("text/markdown"),
                            )]),
                            Default::default(),
                        ),
                        build_stub_response(
                            "https://bar.com/qux.md",
                            StatusCode::OK,
                            HeaderMap::from_iter([(
                                HeaderName::from_static("content-type"),
                                HeaderValue::from_static("text/markdown"),
                            )]),
                            Default::default(),
                        ),
                    ]
                    .into(),
                ),
                &[("/foo/baz.md", ""), ("/foo/qux.md", "")],
                Config::new(
                    vec![url.clone()],
                    Default::default(),
                    [(
                        url.host_str().unwrap_or_default().into(),
                        [("".into(), SiteConfig::default().set_recursive(true).into())].into(),
                    )]
                    .into(),
                )
                .set_root_directory(Some("/foo".into())),
            )
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [
                    (url.into(), vec![Ok(()), Ok(())]),
                    ("https://bar.com/foo/baz.md".into(), vec![]),
                    ("https://bar.com/qux.md".into(), vec![]),
                    ("https://bar.com/robots.txt".into(), vec![]),
                ]
            );
        }

        #[tokio::test]
        async fn validate_scheme_relative_link_in_remote_markdown_file() {
            let url = Url::parse("https://bar.com").unwrap();
            let mut documents = validate_files_with_config(
                StubHttpClient::new(
                    [
                        build_stub_response(
                            "https://bar.com/robots.txt",
                            StatusCode::OK,
                            Default::default(),
                            Default::default(),
                        ),
                        build_stub_response(
                            url.as_str(),
                            StatusCode::OK,
                            HeaderMap::from_iter([(
                                HeaderName::from_static("content-type"),
                                HeaderValue::from_static("text/markdown"),
                            )]),
                            b"[qux](//baz.com/qux.md)".to_vec(),
                        ),
                        build_stub_response(
                            "https://baz.com/robots.txt",
                            StatusCode::OK,
                            Default::default(),
                            Default::default(),
                        ),
                        build_stub_response(
                            "https://baz.com/qux.md",
                            StatusCode::OK,
                            Default::default(),
                            Default::default(),
                        ),
                    ]
                    .into(),
                ),
                &[("/foo/baz.com/qux.md", "")],
                Config::new(
                    vec![url.clone()],
                    Default::default(),
                    [(
                        url.host_str().unwrap_or_default().into(),
                        [("".into(), SiteConfig::default().set_recursive(true).into())].into(),
                    )]
                    .into(),
                )
                .set_root_directory(Some("/foo".into())),
            )
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [
                    (url.into(), vec![Ok(())]),
                    ("https://bar.com/robots.txt".into(), vec![]),
                ]
            );
        }

        #[tokio::test]
        async fn validate_fragment_for_remote_markdown_file() {
            let mut documents = validate(
                StubHttpClient::new(
                    [
                        build_stub_response(
                            "https://bar.com/robots.txt",
                            StatusCode::OK,
                            Default::default(),
                            Default::default(),
                        ),
                        build_stub_response(
                            "https://bar.com",
                            StatusCode::OK,
                            HeaderMap::from_iter([(
                                HeaderName::from_static("content-type"),
                                HeaderValue::from_static("text/markdown"),
                            )]),
                            b"# Foo\n\n[foo](#foo) [bar](#bar)".to_vec(),
                        ),
                    ]
                    .into_iter()
                    .collect(),
                ),
                "https://bar.com",
            )
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [
                    ("https://bar.com/".into(), vec![Ok(()), Ok(())]),
                    ("https://bar.com/robots.txt".into(), vec![]),
                ]
            );
        }

        #[tokio::test]
        async fn validate_remote_markdown_file_not_belonging_to_roots() {
            let mut documents = validate(
                StubHttpClient::new(
                    [
                        build_stub_response(
                            "https://bar.com/robots.txt",
                            StatusCode::OK,
                            Default::default(),
                            Default::default(),
                        ),
                        build_stub_response(
                            "https://bar.com",
                            StatusCode::OK,
                            HeaderMap::from_iter([(
                                HeaderName::from_static("content-type"),
                                HeaderValue::from_static("text/markdown"),
                            )]),
                            b"[baz](https://baz.com)".to_vec(),
                        ),
                        build_stub_response(
                            "https://baz.com/robots.txt",
                            StatusCode::OK,
                            Default::default(),
                            Default::default(),
                        ),
                        build_stub_response(
                            "https://baz.com",
                            StatusCode::OK,
                            HeaderMap::from_iter([(
                                HeaderName::from_static("content-type"),
                                HeaderValue::from_static("text/markdown"),
                            )]),
                            b"[qux](qux.md)".to_vec(),
                        ),
                    ]
                    .into_iter()
                    .collect(),
                ),
                "https://bar.com",
            )
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [
                    ("https://bar.com/".into(), vec![Ok(())]),
                    ("https://bar.com/robots.txt".into(), vec![]),
                ]
            );
        }

        #[tokio::test]
        async fn validate_link_with_file_scheme_in_remote_markdown_file() {
            let url = Url::parse("https://bar.com").unwrap();
            let site = SiteConfig::default()
                .set_scheme(SchemeConfig::new(["file".into(), "https".into()].into()));
            let mut documents = validate_files_with_config(
                StubHttpClient::new(
                    [
                        build_stub_response(
                            "https://bar.com/robots.txt",
                            StatusCode::OK,
                            Default::default(),
                            Default::default(),
                        ),
                        build_stub_response(
                            url.as_str(),
                            StatusCode::OK,
                            HeaderMap::from_iter([(
                                HeaderName::from_static("content-type"),
                                HeaderValue::from_static("text/markdown"),
                            )]),
                            b"[bar](file:///foo/bar.md)".to_vec(),
                        ),
                    ]
                    .into(),
                ),
                &[("/foo/bar.md", "")],
                Config::new(
                    vec![url.clone()],
                    site.clone().into(),
                    [(
                        url.host_str().unwrap_or_default().into(),
                        [("".into(), site.set_recursive(true).into())].into(),
                    )]
                    .into(),
                )
                .set_root_directory(Some("/foo".into())),
            )
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [
                    (url.into(), vec![Err("invalid scheme \"file\"".into())]),
                    ("https://bar.com/robots.txt".into(), vec![]),
                ]
            );
        }

        #[tokio::test]
        async fn validate_data_link() {
            let mut documents = validate_files(&[(
                "/foo/README.md",
                r#"<img src="data:image/svg+xml,<svg xmlns='http://www.w3.org/2000/svg'/>">"#,
            )])
            .await
            .unwrap();

            assert_eq!(
                collect_metrics(&mut documents).await,
                (Metrics::new(2, 0), Metrics::new(1, 0))
            );
        }

        #[tokio::test]
        async fn validate_link_with_other_scheme() {
            let mut documents = validate_files(&[("/foo/README.md", "[bar](mailto:bar@bar.com)")])
                .await
                .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [(ROOT.into(), vec![Ok(())])]
            );
        }

        #[tokio::test]
        async fn validate_ignored_link() {
            let mut documents = validate_files_with_config(
                StubHttpClient::new(Default::default()),
                &[("/foo/README.md", "[bar](bar.md) [baz](baz.md)")],
                Config::new(
                    vec![Url::parse(ROOT).unwrap()],
                    Default::default(),
                    Default::default(),
                )
                .set_ignored_links(vec![Regex::new("bar").unwrap()]),
            )
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [(
                    ROOT.into(),
                    vec![Ok(()), Err("file /foo/baz.md not found".into())]
                )]
            );
        }

        #[tokio::test]
        async fn validate_ignored_link_to_directory_with_readme() {
            let mut documents = validate_files_with_config(
                StubHttpClient::new(Default::default()),
                &[
                    ("/foo/README.md", "[bar](bar/)"),
                    ("/foo/bar/README.md", "[baz](baz.md)"),
                ],
                Config::new(
                    vec![Url::parse(ROOT).unwrap()],
                    Default::default(),
                    Default::default(),
                )
                .set_ignored_links(vec![Regex::new("bar/$").unwrap()]),
            )
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [(ROOT.into(), vec![Ok(())])]
            );
        }

        #[tokio::test]
        async fn validate_link_to_directory_with_ignored_readme() {
            let mut documents = validate_files_with_config(
                StubHttpClient::new(Default::default()),
                &[
                    ("/foo/README.md", "[bar](bar) [bar](bar/#qux)"),
                    ("/foo/bar/README.md", "[baz](baz.md)"),
                ],
                Config::new(
                    vec![Url::parse(ROOT).unwrap()],
                    Default::default(),
                    Default::default(),
                )
                .set_ignored_links(vec![Regex::new("bar/README\\.md").unwrap()]),
            )
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [(ROOT.into(), vec![Ok(()), Ok(())])]
            );
        }

        #[tokio::test]
        async fn validate_text_file() {
            let mut documents = validate_files_with_config(
                StubHttpClient::new(Default::default()),
                &[("/foo/bar.txt", "[baz](baz.md)")],
                Config::new(
                    vec![Url::parse("file:///foo/bar.txt").unwrap()],
                    Default::default(),
                    Default::default(),
                ),
            )
            .await
            .unwrap();

            assert_eq!(collect_results(&mut documents).await, []);
        }

        #[tokio::test]
        async fn validate_directory() {
            let mut documents = validate_files_with_config(
                StubHttpClient::new(Default::default()),
                &[("/foo/bar.md", "[baz](baz.md)")],
                Config::new(
                    vec![Url::parse("file:///foo/").unwrap()],
                    Default::default(),
                    Default::default(),
                ),
            )
            .await
            .unwrap();

            assert_eq!(collect_results(&mut documents).await, []);
        }

        #[tokio::test]
        async fn validate_directory_with_readme() {
            let mut documents = validate_files_with_config(
                StubHttpClient::new(Default::default()),
                &[("/foo/README.md", "[bar](bar.md)")],
                Config::new(
                    vec![Url::parse("file:///foo/").unwrap()],
                    Default::default(),
                    Default::default(),
                ),
            )
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [(ROOT.into(), vec![Err("file /foo/bar.md not found".into())])]
            );
        }

        #[tokio::test]
        async fn validate_missing_file() {
            assert!(matches!(
                validate_files(&[("/foo/bar.md", "")]).await,
                Err(Error::Item(ItemError::FileNotFound(path)))
                    if path == Path::new("/foo/README.md")
            ));
        }

        #[tokio::test]
        async fn validate_file_on_remote_host() {
            assert!(matches!(
                validate_files_with_config(
                    StubHttpClient::new(Default::default()),
                    &[("/foo/README.md", "")],
                    Config::new(
                        vec![Url::parse("file://bar/foo/README.md").unwrap()],
                        Default::default(),
                        Default::default(),
                    ),
                )
                .await,
                Err(Error::Item(ItemError::FileNotFound(_)))
            ));
        }

        #[tokio::test]
        async fn validate_root_outside_root_directory() {
            assert!(matches!(
                validate_files_with_config(
                    StubHttpClient::new(Default::default()),
                    &[("/bar.md", "")],
                    Config::new(
                        vec![Url::parse("file:///bar.md").unwrap()],
                        Default::default(),
                        Default::default(),
                    )
                    .set_root_directory(Some("/foo".into())),
                )
                .await,
                Err(Error::Item(ItemError::FileOutsideRootDirectory(path)))
                    if path == Path::new("/bar.md")
            ));
        }

        #[tokio::test]
        async fn validate_directory_with_readme_outside_root_directory() {
            assert!(matches!(
                validate_files_with_config(
                    StubHttpClient::new(Default::default()),
                    &[
                        (
                            "/foo/README.md",
                            StubEntry::SymbolicLink("/bar/README.md".into())
                        ),
                        ("/bar/README.md", "".into()),
                    ],
                    Config::new(
                        vec![Url::parse("file:///foo/").unwrap()],
                        Default::default(),
                        Default::default(),
                    )
                    .set_root_directory(Some("/foo".into())),
                )
                .await,
                Err(Error::Item(ItemError::FileOutsideRootDirectory(path)))
                    if path == Path::new("/foo/README.md")
            ));
        }

        #[tokio::test]
        async fn validate_missing_link() {
            let mut documents = validate_files(&[("/foo/README.md", "[bar](bar.md)")])
                .await
                .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [(ROOT.into(), vec![Err("file /foo/bar.md not found".into())])]
            );
        }

        #[tokio::test]
        async fn validate_missing_link_with_empty_segment() {
            let mut documents = validate_files(&[("/foo/README.md", "[bar](.//bar.md)")])
                .await
                .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [(ROOT.into(), vec![Err("file /foo/bar.md not found".into())])]
            );
        }

        #[tokio::test]
        async fn validate_missing_link_in_missing_directory() {
            let mut documents = validate_files(&[("/foo/README.md", "[baz](bar/baz.md)")])
                .await
                .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [(
                    ROOT.into(),
                    vec![Err("file /foo/bar/baz.md not found".into())]
                )]
            );
        }

        #[tokio::test]
        async fn validate_missing_image() {
            let mut documents = validate_files(&[("/foo/README.md", "![bar](bar.png)")])
                .await
                .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [(ROOT.into(), vec![Err("file /foo/bar.png not found".into())])]
            );
        }

        #[tokio::test]
        async fn validate_missing_fragment() {
            let mut documents = validate_files(&[
                ("/foo/README.md", "[bar](bar.md#baz)"),
                ("/foo/bar.md", "# Qux"),
            ])
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [(ROOT.into(), vec![Err("element for #baz not found".into())])]
            );
        }

        #[tokio::test]
        async fn validate_missing_fragment_in_readme() {
            let mut documents = validate_files(&[
                ("/foo/README.md", "[bar](bar/#baz)"),
                ("/foo/bar/README.md", "# Qux"),
            ])
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [(ROOT.into(), vec![Err("element for #baz not found".into())])]
            );
        }

        #[tokio::test]
        async fn validate_missing_fragment_with_non_ascii_characters() {
            let mut documents = validate_files(&[
                ("/foo/README.md", "[bar](bar.md#日本語)"),
                ("/foo/bar.md", ""),
            ])
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [(
                    ROOT.into(),
                    vec![Err("element for #日本語 not found".into())]
                )]
            );
        }

        #[tokio::test]
        async fn validate_fragment_in_different_case() {
            let mut documents = validate_files(&[
                ("/foo/README.md", "[bar](bar.md#Baz)"),
                ("/foo/bar.md", "# Baz"),
            ])
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [(ROOT.into(), vec![Err("element for #Baz not found".into())])]
            );
        }

        #[tokio::test]
        async fn validate_missing_fragment_in_same_file() {
            let mut documents = validate_files(&[("/foo/README.md", "[foo](#foo)")])
                .await
                .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [(ROOT.into(), vec![Err("element for #foo not found".into())])]
            );
        }

        #[tokio::test]
        async fn validate_missing_fragment_with_unmatched_pattern() {
            let mut documents = validate_files_with_config(
                StubHttpClient::new(Default::default()),
                &[("/foo/README.md", "[bar](bar.md#baz)"), ("/foo/bar.md", "")],
                Config::new(
                    vec![Url::parse(ROOT).unwrap()],
                    SiteConfig::default()
                        .set_ignored_fragments(vec![Regex::new("^(?:qux)$").unwrap()])
                        .into(),
                    Default::default(),
                ),
            )
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [(ROOT.into(), vec![Err("element for #baz not found".into())])]
            );
        }

        #[tokio::test]
        async fn validate_missing_fragment_for_html_file() {
            let mut documents = validate_files(&[
                ("/foo/README.md", "[bar](bar.html#baz)"),
                ("/foo/bar.html", r#"<p id="qux"></p>"#),
            ])
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [(ROOT.into(), vec![Err("element for #baz not found".into())])]
            );
        }

        #[tokio::test]
        async fn validate_heading_fragment_for_html_file() {
            let mut documents = validate_files(&[
                ("/foo/README.md", "[bar](bar.html#baz)"),
                ("/foo/bar.html", "<h1>Baz</h1>"),
            ])
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [(ROOT.into(), vec![Err("element for #baz not found".into())])]
            );
        }

        #[tokio::test]
        async fn validate_missing_fragment_for_svg_file() {
            let mut documents = validate_files(&[
                ("/foo/README.md", "![bar](bar.svg#baz)"),
                (
                    "/foo/bar.svg",
                    r#"<svg xmlns="http://www.w3.org/2000/svg"><g id="qux"/></svg>"#,
                ),
            ])
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [(ROOT.into(), vec![Err("element for #baz not found".into())])]
            );
        }

        #[tokio::test]
        async fn validate_stylesheet_links_to_html_and_markdown_files() {
            let mut documents = validate_files_with_root(
                HTML_ROOT,
                &[
                    (
                        "/foo/index.html",
                        r#"<link rel="stylesheet" href="bar.html"><link rel="stylesheet" href="baz.md">"#,
                    ),
                    ("/foo/bar.html", ""),
                    ("/foo/baz.md", ""),
                ],
            )
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [(
                    HTML_ROOT.into(),
                    vec![
                        Err("content type expected text/css but got text/html".into()),
                        Err("content type expected text/css but got text/markdown".into()),
                    ]
                )]
            );
        }

        #[tokio::test]
        async fn validate_stylesheet_link_to_directory_with_readme() {
            let mut documents = validate_files_with_root(
                HTML_ROOT,
                &[
                    ("/foo/index.html", r#"<link rel="stylesheet" href="bar/">"#),
                    ("/foo/bar/README.md", ""),
                ],
            )
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [(
                    HTML_ROOT.into(),
                    vec![Err(
                        "content type expected text/css but got text/markdown".into()
                    )]
                )]
            );
        }

        #[tokio::test]
        async fn validate_import_of_svg_file() {
            let mut documents = validate_files_with_root(
                CSS_ROOT,
                &[
                    ("/foo/bar.css", r#"@import "baz.svg";"#),
                    (
                        "/foo/baz.svg",
                        r#"<svg xmlns="http://www.w3.org/2000/svg"/>"#,
                    ),
                ],
            )
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [(
                    CSS_ROOT.into(),
                    vec![Err(
                        "content type expected text/css but got image/svg+xml".into()
                    )]
                )]
            );
        }

        #[tokio::test]
        async fn validate_sitemap_link_to_html_file() {
            let mut documents = validate_files_with_root(
                HTML_ROOT,
                &[
                    ("/foo/index.html", r#"<link rel="sitemap" href="bar.html">"#),
                    ("/foo/bar.html", ""),
                ],
            )
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [(
                    HTML_ROOT.into(),
                    vec![Err("content type expected */xml but got text/html".into())]
                )]
            );
        }

        #[tokio::test]
        async fn validate_stylesheet_symbolic_link_to_html_file_before_target() {
            let mut documents = validate_files_with_root(
                HTML_ROOT,
                &[
                    (
                        "/foo/index.html",
                        r#"<link rel="stylesheet" href="bar.css"><a href="baz.html"></a>"#.into(),
                    ),
                    ("/foo/bar.css", StubEntry::SymbolicLink("baz.html".into())),
                    ("/foo/baz.html", "<p>foo</p>".into()),
                ],
            )
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [
                    ("file:///foo/baz.html".into(), vec![]),
                    (
                        HTML_ROOT.into(),
                        vec![
                            Err("content type expected text/css but got text/html".into()),
                            Ok(()),
                        ]
                    ),
                ]
            );
        }

        #[tokio::test]
        async fn validate_stylesheet_symbolic_link_to_html_file_after_target() {
            let mut documents = validate_files_with_root(
                HTML_ROOT,
                &[
                    (
                        "/foo/index.html",
                        r#"<a href="baz.html"></a><link rel="stylesheet" href="bar.css">"#.into(),
                    ),
                    ("/foo/bar.css", StubEntry::SymbolicLink("baz.html".into())),
                    ("/foo/baz.html", "<p>foo</p>".into()),
                ],
            )
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [
                    ("file:///foo/baz.html".into(), vec![]),
                    (
                        HTML_ROOT.into(),
                        vec![
                            Ok(()),
                            Err("content type expected text/css but got text/html".into()),
                        ]
                    ),
                ]
            );
        }

        #[tokio::test]
        async fn validate_invalid_content_in_html_file() {
            let mut documents = validate_files_with_config(
                StubHttpClient::new(Default::default()),
                &[(
                    "/foo/index.html",
                    indoc! {r#"
                        <html>
                            <head>
                                <title>foo</title>
                            </head>
                            <body>
                                <div foo="bar"></div>
                            </body>
                        </html>
                    "#},
                )],
                Config::new(
                    vec![Url::parse(HTML_ROOT).unwrap()],
                    SiteConfig::default()
                        .set_validation(
                            ValidationConfig::default().set_html(Some(MarkupConfig::default())),
                        )
                        .into(),
                    Default::default(),
                ),
            )
            .await
            .unwrap();

            assert_eq!(
                collect_errors(&mut documents).await,
                ["invalid attributes: foo (not allowed)".into()].into()
            );
        }

        #[tokio::test]
        async fn validate_invalid_content_in_svg_file() {
            let mut documents = validate_files_with_config(
                StubHttpClient::new(Default::default()),
                &[(
                    "/foo/bar.svg",
                    r#"<svg xmlns="http://www.w3.org/2000/svg"><circle foo="bar"/></svg>"#,
                )],
                Config::new(
                    vec![Url::parse(SVG_ROOT).unwrap()],
                    SiteConfig::default()
                        .set_validation(
                            ValidationConfig::default().set_svg(Some(MarkupConfig::default())),
                        )
                        .into(),
                    Default::default(),
                ),
            )
            .await
            .unwrap();

            assert_eq!(
                collect_errors(&mut documents).await,
                ["invalid attributes: foo (not allowed)".into()].into()
            );
        }

        #[tokio::test]
        async fn validate_invalid_content_in_css_file() {
            let mut documents =
                validate_files_with_root(CSS_ROOT, &[("/foo/bar.css", "@unknown-rule { x }")])
                    .await
                    .unwrap();

            assert_eq!(
                collect_errors(&mut documents).await,
                ["invalid CSS: Unknown at rule: @unknown-rule at 1:14".into()].into()
            );
        }

        #[tokio::test]
        async fn validate_link_outside_root_directory() {
            let mut documents = validate_files(&[
                ("/foo/README.md", "[bar](../bar.md) [baz](/../baz.md)"),
                ("/bar.md", ""),
                ("/baz.md", ""),
            ])
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [(
                    ROOT.into(),
                    vec![
                        Err("file /bar.md outside root directory".into()),
                        Err("file /baz.md outside root directory".into())
                    ]
                )]
            );
        }

        #[tokio::test]
        async fn validate_link_outside_root_directory_in_html_file() {
            let mut documents = validate_files_with_root(
                HTML_ROOT,
                &[
                    (
                        "/foo/index.html",
                        r#"<a href="../bar.html"></a><a href="/../baz.html"></a>"#,
                    ),
                    ("/bar.html", ""),
                    ("/baz.html", ""),
                ],
            )
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [(
                    HTML_ROOT.into(),
                    vec![
                        Err("file /bar.html outside root directory".into()),
                        Err("file /baz.html outside root directory".into())
                    ]
                )]
            );
        }

        #[tokio::test]
        async fn validate_link_outside_root_directory_in_svg_file() {
            let mut documents = validate_files_with_root(
                SVG_ROOT,
                &[
                    (
                        "/foo/bar.svg",
                        r#"<svg xmlns="http://www.w3.org/2000/svg"><image href="../baz.png"/></svg>"#,
                    ),
                    ("/baz.png", ""),
                ],
            )
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [(
                    SVG_ROOT.into(),
                    vec![Err("file /baz.png outside root directory".into())]
                )]
            );
        }

        #[tokio::test]
        async fn validate_link_outside_root_directory_in_css_file() {
            let mut documents = validate_files_with_root(
                CSS_ROOT,
                &[
                    ("/foo/bar.css", "p { background: url(../baz.png); }"),
                    ("/baz.png", ""),
                ],
            )
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [(
                    CSS_ROOT.into(),
                    vec![Err("file /baz.png outside root directory".into())]
                )]
            );
        }

        #[tokio::test]
        async fn validate_base_element_outside_root_directory() {
            let mut documents = validate_files_with_root(
                HTML_ROOT,
                &[
                    (
                        "/foo/index.html",
                        r#"<base href="../"><a href="bar.html"></a>"#,
                    ),
                    ("/bar.html", ""),
                ],
            )
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [(
                    HTML_ROOT.into(),
                    vec![Err("file /bar.html outside root directory".into())]
                )]
            );
        }

        #[tokio::test]
        async fn validate_symbolic_link_outside_root_directory() {
            let mut documents = validate_files(&[
                ("/foo/README.md", "[bar](bar.md)".into()),
                ("/foo/bar.md", StubEntry::SymbolicLink("/baz/qux.md".into())),
                ("/baz/qux.md", "[quux](quux.md)".into()),
            ])
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [(
                    ROOT.into(),
                    vec![Err("file /foo/bar.md outside root directory".into())]
                )]
            );
        }

        #[tokio::test]
        async fn validate_symbolic_link_to_readme_outside_root_directory() {
            let mut documents = validate_files(&[
                ("/foo/README.md", "[bar](bar/)".into()),
                (
                    "/foo/bar/README.md",
                    StubEntry::SymbolicLink("/baz/README.md".into()),
                ),
                ("/baz/README.md", "[qux](qux.md)".into()),
            ])
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [(
                    ROOT.into(),
                    vec![Err("file /foo/bar/README.md outside root directory".into())]
                )]
            );
        }

        #[tokio::test]
        async fn validate_link_in_symbolic_link_outside_root_directory() {
            let mut documents = validate_files(&[
                (
                    "/foo/README.md",
                    "[qux](bar/qux.md) [quux](bar/quux.md)".into(),
                ),
                ("/foo/bar", StubEntry::SymbolicLink("/baz".into())),
                ("/baz/qux.md", "".into()),
            ])
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [(
                    ROOT.into(),
                    vec![
                        Err("file /foo/bar/qux.md outside root directory".into()),
                        Err("file /foo/bar/quux.md outside root directory".into())
                    ]
                )]
            );
        }

        #[tokio::test]
        async fn validate_link_through_symbolic_link_into_root_directory() {
            let mut documents = validate_files(&[
                ("/foo/README.md", "[qux](../bar/qux.md)".into()),
                ("/bar", StubEntry::SymbolicLink("/foo/baz".into())),
                ("/foo/baz/qux.md", "".into()),
            ])
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [(
                    ROOT.into(),
                    vec![Err("file /bar/qux.md outside root directory".into())]
                )]
            );
        }

        #[cfg(unix)]
        #[tokio::test]
        async fn validate_symbolic_links_outside_root_directory_in_file_system() {
            let directory = tempdir().unwrap();
            let directory = canonicalize(directory.path()).await.unwrap();

            create_dir_all(directory.join("foo")).await.unwrap();
            create_dir_all(directory.join("baz")).await.unwrap();
            write(
                directory.join("foo/README.md"),
                "[bar](bar.md) [qux](baz/qux.md) [quux](baz/quux.md)",
            )
            .await
            .unwrap();
            write(directory.join("bar.md"), "").await.unwrap();
            write(directory.join("baz/qux.md"), "").await.unwrap();
            symlink(directory.join("bar.md"), directory.join("foo/bar.md"))
                .await
                .unwrap();
            symlink(directory.join("baz"), directory.join("foo/baz"))
                .await
                .unwrap();

            let mut documents = validate_root_in_file_system(
                &directory.join("foo/README.md"),
                &directory.join("foo"),
            )
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [(
                    Url::from_file_path(directory.join("foo/README.md"))
                        .unwrap()
                        .into(),
                    vec![
                        Err(format!(
                            "file {} outside root directory",
                            directory.join("foo/bar.md").display()
                        )),
                        Err(format!(
                            "file {} outside root directory",
                            directory.join("foo/baz/qux.md").display()
                        )),
                        Err(format!(
                            "file {} outside root directory",
                            directory.join("foo/baz/quux.md").display()
                        ))
                    ]
                )]
            );
        }

        #[tokio::test]
        async fn validate_link_outside_root_directory_with_encoded_slashes() {
            let mut documents = validate_files(&[
                ("/foo/README.md", "[bar](bar%2F..%2F..)"),
                ("/foo/bar/baz.md", ""),
            ])
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [(
                    ROOT.into(),
                    vec![Err("file /foo/bar%2F..%2F.. not found".into())]
                )]
            );
        }

        #[tokio::test]
        async fn validate_circular_symbolic_links() {
            let mut documents = validate_files(&[
                ("/foo/README.md", "[bar](bar.md)".into()),
                ("/foo/bar.md", StubEntry::SymbolicLink("baz.md".into())),
                ("/foo/baz.md", StubEntry::SymbolicLink("bar.md".into())),
            ])
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [(ROOT.into(), vec![Err("too many symbolic links".into())])]
            );
        }

        #[tokio::test]
        async fn validate_link_with_file_scheme() {
            let mut documents = validate_files_with_config(
                StubHttpClient::new(Default::default()),
                &[
                    ("/foo/README.md", "[bar](file:///foo/bar.md)"),
                    ("/foo/bar.md", ""),
                ],
                Config::new(
                    vec![Url::parse(ROOT).unwrap()],
                    SiteConfig::default()
                        .set_scheme(SchemeConfig::new(["file".into()].into()))
                        .into(),
                    Default::default(),
                ),
            )
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [(ROOT.into(), vec![Err("invalid scheme \"file\"".into())])]
            );
        }

        #[tokio::test]
        async fn validate_link_with_file_scheme_in_html_file() {
            let mut documents = validate_files_with_config(
                StubHttpClient::new(Default::default()),
                &[
                    ("/foo/index.html", r#"<a href="file:///foo/bar.html"></a>"#),
                    ("/foo/bar.html", ""),
                ],
                Config::new(
                    vec![Url::parse(HTML_ROOT).unwrap()],
                    SiteConfig::default()
                        .set_scheme(SchemeConfig::new(["file".into()].into()))
                        .into(),
                    Default::default(),
                ),
            )
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [(
                    HTML_ROOT.into(),
                    vec![Err("invalid scheme \"file\"".into())]
                )]
            );
        }

        #[tokio::test]
        async fn validate_link_with_file_scheme_in_svg_file() {
            let mut documents = validate_files_with_config(
                StubHttpClient::new(Default::default()),
                &[
                    (
                        "/foo/bar.svg",
                        r#"<svg xmlns="http://www.w3.org/2000/svg"><image href="file:///foo/baz.png"/></svg>"#,
                    ),
                    ("/foo/baz.png", ""),
                ],
                Config::new(
                    vec![Url::parse(SVG_ROOT).unwrap()],
                    SiteConfig::default()
                        .set_scheme(SchemeConfig::new(["file".into()].into()))
                        .into(),
                    Default::default(),
                ),
            )
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [(SVG_ROOT.into(), vec![Err("invalid scheme \"file\"".into())])]
            );
        }

        #[tokio::test]
        async fn validate_link_with_file_scheme_in_css_file() {
            let mut documents = validate_files_with_config(
                StubHttpClient::new(Default::default()),
                &[
                    (
                        "/foo/bar.css",
                        "p { background: url(file:///foo/baz.png); }",
                    ),
                    ("/foo/baz.png", ""),
                ],
                Config::new(
                    vec![Url::parse(CSS_ROOT).unwrap()],
                    SiteConfig::default()
                        .set_scheme(SchemeConfig::new(["file".into()].into()))
                        .into(),
                    Default::default(),
                ),
            )
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [(CSS_ROOT.into(), vec![Err("invalid scheme \"file\"".into())])]
            );
        }

        #[tokio::test]
        async fn validate_base_element_with_file_scheme() {
            let mut documents = validate_files_with_root(
                HTML_ROOT,
                &[
                    (
                        "/foo/index.html",
                        r#"<base href="file:///foo/bar/"><a href="baz.html"></a>"#,
                    ),
                    ("/foo/baz.html", ""),
                    ("/foo/bar/baz.html", ""),
                ],
            )
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [
                    ("file:///foo/baz.html".into(), vec![]),
                    (
                        HTML_ROOT.into(),
                        vec![Err("invalid scheme \"file\"".into()), Ok(())]
                    ),
                ]
            );
        }

        #[tokio::test]
        async fn validate_relative_link_in_data_svg_in_html_file() {
            let mut documents = validate_files_with_root(
                HTML_ROOT,
                &[
                    (
                        "/foo/index.html",
                        r#"<img src="data:image/svg+xml,<svg xmlns='http://www.w3.org/2000/svg'><a href='bar.html'/></svg>">"#,
                    ),
                    ("/foo/bar.html", ""),
                ],
            )
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [
                    (
                        "data:image/svg+xml,<svg xmlns='http://www.w3.org/2000/svg'><a href='bar.html'/></svg>".into(),
                        vec![Err("relative URL with a cannot-be-a-base base".into())]
                    ),
                    (HTML_ROOT.into(), vec![Ok(())]),
                ]
            );
        }

        #[tokio::test]
        async fn validate_relative_link_in_data_svg_in_css_file() {
            let mut documents = validate_files_with_root(
                CSS_ROOT,
                &[
                    (
                        "/foo/bar.css",
                        r#"p { background: url("data:image/svg+xml,<svg xmlns='http://www.w3.org/2000/svg'><a href='baz.html'/></svg>"); }"#,
                    ),
                    ("/foo/baz.html", ""),
                ],
            )
            .await
            .unwrap();

            assert_eq!(
                collect_results(&mut documents).await,
                [
                    (
                        "data:image/svg+xml,<svg xmlns='http://www.w3.org/2000/svg'><a href='baz.html'/></svg>".into(),
                        vec![Err("relative URL with a cannot-be-a-base base".into())]
                    ),
                    (CSS_ROOT.into(), vec![Ok(())]),
                ]
            );
        }
    }

    mod content_type {
        use super::*;
        use pretty_assertions::assert_eq;

        fn response(content_type: &'static str) -> Response {
            Response::new(
                Url::parse("https://foo.com").unwrap(),
                StatusCode::OK,
                HeaderMap::from_iter([(
                    HeaderName::from_static("content-type"),
                    HeaderValue::from_static(content_type),
                )]),
                Default::default(),
                Default::default(),
            )
        }

        #[test]
        fn accept_html_with_charset_parameter() {
            assert_eq!(
                WebValidator::validate_document_type(
                    &response("text/html; charset=utf-8"),
                    Some(DocumentType::Html),
                )
                .unwrap(),
                Some(DocumentType::Html)
            );
        }

        #[test]
        fn accept_uppercase_html() {
            assert_eq!(
                WebValidator::validate_document_type(
                    &response("TEXT/HTML"),
                    Some(DocumentType::Html)
                )
                .unwrap(),
                Some(DocumentType::Html)
            );
        }

        #[test]
        fn accept_markdown_with_charset_parameter() {
            assert_eq!(
                WebValidator::validate_document_type(
                    &response("text/markdown; charset=utf-8"),
                    Some(DocumentType::Markdown),
                )
                .unwrap(),
                Some(DocumentType::Markdown)
            );
        }

        #[test]
        fn accept_robots_with_charset_parameter() {
            assert_eq!(
                WebValidator::validate_document_type(
                    &response("text/plain; charset=utf-8"),
                    Some(DocumentType::Robots),
                )
                .unwrap(),
                Some(DocumentType::Robots)
            );
        }

        #[test]
        fn accept_uppercase_sitemap_xml() {
            assert_eq!(
                WebValidator::validate_document_type(
                    &response("Application/XML"),
                    Some(DocumentType::Sitemap),
                )
                .unwrap(),
                Some(DocumentType::Sitemap)
            );
        }

        #[test]
        fn accept_svg_with_surrounding_whitespace_and_charset() {
            assert_eq!(
                WebValidator::validate_document_type(
                    &response("image/svg+xml ; charset=utf-8"),
                    Some(DocumentType::Svg),
                )
                .unwrap(),
                Some(DocumentType::Svg)
            );
        }

        #[test]
        fn sniff_markdown() {
            assert_eq!(
                WebValidator::validate_document_type(&response("text/markdown"), None).unwrap(),
                Some(DocumentType::Markdown)
            );
        }

        #[test]
        fn sniff_markdown_with_charset_parameter() {
            assert_eq!(
                WebValidator::validate_document_type(
                    &response("text/markdown; charset=utf-8"),
                    None
                )
                .unwrap(),
                Some(DocumentType::Markdown)
            );
        }

        #[test]
        fn sniff_uppercase_svg() {
            assert_eq!(
                WebValidator::validate_document_type(&response("Image/SVG+XML"), None).unwrap(),
                Some(DocumentType::Svg)
            );
        }

        #[test]
        fn reject_non_html_for_html() {
            assert!(matches!(
                WebValidator::validate_document_type(
                    &response("application/json"),
                    Some(DocumentType::Html),
                ),
                Err(ItemError::ContentTypeInvalid {
                    expected: "text/html",
                    ..
                })
            ));
        }

        #[test]
        fn reject_non_markdown_for_markdown() {
            assert!(matches!(
                WebValidator::validate_document_type(
                    &response("text/html"),
                    Some(DocumentType::Markdown),
                ),
                Err(ItemError::ContentTypeInvalid {
                    expected: "text/markdown",
                    ..
                })
            ));
        }

        #[test]
        fn reject_non_plain_for_robots() {
            assert!(matches!(
                WebValidator::validate_document_type(
                    &response("text/html"),
                    Some(DocumentType::Robots),
                ),
                Err(ItemError::ContentTypeInvalid {
                    expected: "text/plain",
                    ..
                })
            ));
        }

        #[test]
        fn reject_non_xml_for_sitemap() {
            assert!(matches!(
                WebValidator::validate_document_type(
                    &response("text/html"),
                    Some(DocumentType::Sitemap),
                ),
                Err(ItemError::ContentTypeInvalid {
                    expected: "*/xml",
                    ..
                })
            ));
        }

        #[test]
        fn report_trimmed_original_case_media_type_on_mismatch() {
            let ItemError::ContentTypeInvalid { actual, expected } =
                WebValidator::validate_document_type(
                    &response("  Application/JSON ; charset=utf-8"),
                    Some(DocumentType::Html),
                )
                .unwrap_err()
            else {
                panic!("expected a content type error");
            };

            assert_eq!(actual, "Application/JSON");
            assert_eq!(expected, "text/html");
        }
    }

    mod robots {
        use super::*;
        use pretty_assertions::assert_eq;

        #[tokio::test]
        async fn ignore_link_with_robots_txt() {
            let html_headers = HeaderMap::from_iter([(
                HeaderName::from_static("content-type"),
                HeaderValue::from_static("text/html"),
            )]);
            let mut documents = validate(
                StubHttpClient::new(
                    [
                        build_stub_response(
                            "https://foo.com/robots.txt",
                            StatusCode::OK,
                            Default::default(),
                            indoc!(
                                "
                            User-agent: *
                            Disallow: /bar
                            "
                            )
                            .as_bytes()
                            .to_vec(),
                        ),
                        build_stub_response(
                            "https://foo.com",
                            StatusCode::OK,
                            html_headers.clone(),
                            r#"<a href="https://foo.com/bar"/>"#.as_bytes().to_vec(),
                        ),
                        build_stub_response(
                            "https://foo.com/bar",
                            StatusCode::OK,
                            html_headers.clone(),
                            Default::default(),
                        ),
                    ]
                    .into_iter()
                    .collect(),
                ),
                "https://foo.com",
            )
            .await
            .unwrap();

            assert_eq!(
                collect_metrics(&mut documents).await,
                (Metrics::new(2, 0), Metrics::new(1, 0))
            );
        }

        #[tokio::test]
        async fn handle_missing_robots_txt() {
            let html_headers = HeaderMap::from_iter([(
                HeaderName::from_static("content-type"),
                HeaderValue::from_static("text/html"),
            )]);
            let mut documents = validate(
                StubHttpClient::new(
                    [
                        build_stub_response(
                            "https://foo.com/robots.txt",
                            StatusCode::NOT_FOUND,
                            Default::default(),
                            Default::default(),
                        ),
                        build_stub_response(
                            "https://foo.com",
                            StatusCode::OK,
                            html_headers.clone(),
                            r#"<a href="https://foo.com/bar"/>"#.as_bytes().to_vec(),
                        ),
                        build_stub_response(
                            "https://foo.com/bar",
                            StatusCode::OK,
                            html_headers.clone(),
                            Default::default(),
                        ),
                    ]
                    .into_iter()
                    .collect(),
                ),
                "https://foo.com",
            )
            .await
            .unwrap();

            assert_eq!(
                collect_metrics(&mut documents).await,
                (Metrics::new(2, 0), Metrics::new(1, 0))
            );
        }

        #[tokio::test]
        async fn handle_redirected_robots_txt() {
            let html_headers = HeaderMap::from_iter([(
                HeaderName::from_static("content-type"),
                HeaderValue::from_static("text/html"),
            )]);
            let mut documents = validate(
                StubHttpClient::new(
                    [
                        build_stub_response(
                            "https://foo.com/robots.txt",
                            StatusCode::PERMANENT_REDIRECT,
                            HeaderMap::from_iter([(
                                HeaderName::from_static("location"),
                                HeaderValue::from_static("/foo/robots.txt"),
                            )]),
                            Default::default(),
                        ),
                        build_stub_response(
                            "https://foo.com/foo/robots.txt",
                            StatusCode::OK,
                            Default::default(),
                            Default::default(),
                        ),
                        build_stub_response(
                            "https://foo.com",
                            StatusCode::OK,
                            html_headers.clone(),
                            Default::default(),
                        ),
                    ]
                    .into_iter()
                    .collect(),
                ),
                "https://foo.com",
            )
            .await
            .unwrap();

            assert_eq!(
                collect_metrics(&mut documents).await,
                (Metrics::new(2, 0), Metrics::new(0, 0))
            );
        }

        #[tokio::test]
        async fn handle_sitemap_link() {
            let html_headers = HeaderMap::from_iter([(
                HeaderName::from_static("content-type"),
                HeaderValue::from_static("text/html"),
            )]);

            let mut documents = validate(
                StubHttpClient::new(
                    [
                        build_stub_response(
                            "https://foo.com/robots.txt",
                            StatusCode::OK,
                            Default::default(),
                            indoc!(
                                "
                                User-agent: *
                                Allow: /

                                Sitemap: https://foo.com/sitemap.xml
                                "
                            )
                            .as_bytes()
                            .to_vec(),
                        ),
                        build_stub_response(
                            "https://foo.com/sitemap.xml",
                            StatusCode::OK,
                            HeaderMap::from_iter([(
                                HeaderName::from_static("content-type"),
                                HeaderValue::from_static("application/xml"),
                            )]),
                            r#"
                            <?xml version="1.0" encoding="UTF-8"?>
                            <urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">
                                <url>
                                    <loc>https://foo.com/bar</loc>
                                </url>
                            </urlset>
                            "#
                            .as_bytes()
                            .to_vec(),
                        ),
                        build_stub_response(
                            "https://foo.com",
                            StatusCode::OK,
                            html_headers.clone(),
                            Default::default(),
                        ),
                        build_stub_response(
                            "https://foo.com/bar",
                            StatusCode::OK,
                            html_headers,
                            Default::default(),
                        ),
                    ]
                    .into_iter()
                    .collect(),
                ),
                "https://foo.com",
            )
            .await
            .unwrap();

            assert_eq!(
                collect_metrics(&mut documents).await,
                (Metrics::new(4, 0), Metrics::new(2, 0))
            );
        }
    }
}

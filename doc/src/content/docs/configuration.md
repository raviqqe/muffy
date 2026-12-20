---
title: Configuration
description: How to configure Muffy
---

The `muffy check` command reads a configuration file written in [the TOML format](https://toml.io). It uses a file named `muffy.toml` in the current directory or its closest ancestor directory unless a path to a configuration file is given as a command line argument.

## Example

```toml
[cache]
persistent = true

[sites.default]
statuses = [200, 403]

[sites.main]
extend = "default"
roots = ["https://example.com/"]
recurse = true
```

With this configuration, Muffy crawls pages under `https://example.com/` recursively, checks every link on them accepting responses with the status codes of 200 and 403, and caches responses on the file system across runs.

## Global options

| Name          | Description                                                                                 | Default                       |
| ------------- | ------------------------------------------------------------------------------------------- | ----------------------------- |
| `extend`      | A path to another configuration file to inherit options from, relative to the current file. | None                          |
| `concurrency` | A maximum number of concurrent HTTP requests.                                               | A half of the open file limit |
| `cache`       | [Cache options](#cache)                                                                     |                               |
| `rate_limit`  | [Rate limit options](#rate_limit) applied to all requests.                                  | None                          |
| `sites`       | [Site options](#site-options)                                                               |                               |

Options set in a configuration file override ones in another file it extends.

### `cache`

| Name         | Description                                                | Default |
| ------------ | ---------------------------------------------------------- | ------- |
| `persistent` | Whether to cache responses on the file system across runs. | `false` |

### `rate_limit`

A rate limit allows only a given number of requests in each time window. Both fields are required.

| Name     | Description                                       |
| -------- | ------------------------------------------------- |
| `supply` | A number of requests allowed in each time window. |
| `window` | A [duration](#durations) of a time window.        |

## Site options

The `sites` field is a table of site options under arbitrary site names. A site is a set of URLs specified by its `roots` field; its options apply to every URL under one of the root URLs. A site without the `roots` field is the default site whose options apply to all URLs that belong to no other site, and only one such site can exist. A site with an empty `roots` field never matches any URL and works only as a parent of other sites.

Muffy crawls pages under the root URLs of sites with the `recurse` option enabled and checks links on them. A site inherits options it leaves unset from another site specified by its `extend` field.

Muffy also validates SVG images embedded as `data` URLs (e.g. `data:image/svg+xml,...`) in crawled pages. Such images inherit the options of the sites of documents that contain them.

Muffy also validates Markdown pages served with the `text/markdown` media type. Unlike for [local Markdown files](#local-files), links in them resolve against their URLs, and fragments of links to them are not checked.

Muffy checks that fragments of link URLs (e.g. `#foo`) exist in target documents. The `ignored_fragments` option is a list of regular expressions that must match full fragments to skip such checks.

| Name                | Description                                                      | Default             |
| ------------------- | ---------------------------------------------------------------- | ------------------- |
| `cache`             | [Cache options](#sitesnamecache)                                 |                     |
| `concurrency`       | A maximum number of concurrent HTTP requests to a site.          | None                |
| `extend`            | A name of another site to inherit options from.                  | None                |
| `headers`           | A table of HTTP header names to values sent in requests.         | `{}`                |
| `ignore`            | Whether to skip checking links that match root URLs of a site.   | `false`             |
| `ignored_fragments` | Patterns of fragments of link URLs to ignore.                    | `[]`                |
| `max_redirects`     | A maximum number of redirects to follow.                         | `16`                |
| `rate_limit`        | [Rate limit options](#rate_limit) applied to requests to a site. | None                |
| `recurse`           | Whether to crawl pages under root URLs recursively.              | `false`             |
| `retry`             | [Retry options](#sitesnameretry)                                 |                     |
| `roots`             | Root URLs or paths of local files of a site.                     | None                |
| `schemes`           | URL schemes to accept.                                           | `["http", "https"]` |
| `statuses`          | Response status codes to accept.                                 | `[200]`             |
| `timeout`           | A [duration](#durations) of a request timeout.                   | `"30s"`             |
| `validation`        | [Validation options](#sitesnamevalidation)                       |                     |

### `sites.<name>.cache`

| Name                     | Description                                                                                       | Default |
| ------------------------ | ------------------------------------------------------------------------------------------------- | ------- |
| `max_age`                | A [duration](#durations) for which cached responses are considered fresh.                         | `"0s"`  |
| `stale_while_revalidate` | An additional [duration](#durations) for which stale cached responses are used while revalidated. | `"0s"`  |

### `sites.<name>.retry`

Requests failing with errors are always retried up to the given count while responses are retried only if their status codes are listed in the `statuses` field. An interval between attempts starts at the `interval.initial` duration, is multiplied by the `factor` value after every attempt, and never exceeds the `interval.cap` duration.

| Name               | Description                                            | Default |
| ------------------ | ------------------------------------------------------ | ------- |
| `count`            | A maximum number of retries.                           | `0`     |
| `factor`           | A multiplier applied to an interval after every retry. | `0`     |
| `interval.initial` | An initial [duration](#durations) of an interval.      | `"0s"`  |
| `interval.cap`     | A maximum [duration](#durations) of an interval.       | None    |
| `statuses`         | Response status codes to retry.                        | `[]`    |

### `sites.<name>.validation`

Markup validation is experimental. HTML and SVG documents are validated only if the `html` and `svg` fields are set even to empty tables respectively.

| Name   | Description                                          | Default |
| ------ | ---------------------------------------------------- | ------- |
| `html` | [Markup options](#markup-options) for HTML documents | None    |
| `svg`  | [Markup options](#markup-options) for SVG documents  | None    |

#### Markup options

The patterns are regular expressions that must match full element or attribute names.

| Name                 | Description                            | Default |
| -------------------- | -------------------------------------- | ------- |
| `ignored_attributes` | Patterns of attribute names to ignore. | `[]`    |
| `ignored_elements`   | Patterns of element names to ignore.   | `[]`    |

## Local files

The `roots` field of a site also accepts paths of local files, which are relative to the configuration file that contains them. As with root URLs, Muffy validates those files only in sites with the `recurse` option enabled.

```toml
[sites.documents]
roots = ["README.md"]
recurse = true
```

Muffy validates local documents, which are regular files with the following extensions. The extensions are case-insensitive.

| Type     | Extensions         |
| -------- | ------------------ |
| Markdown | `.md`, `.markdown` |
| HTML     | `.html`, `.htm`    |
| SVG      | `.svg`             |
| CSS      | `.css`             |

Muffy validates local HTML, SVG, and CSS files in the same way as ones on websites.

If a link or a local root refers to a directory that contains a `README.md` or `README.markdown` file, Muffy treats it as referring to the file instead, as GitHub shows the file on the page of the directory. If the directory contains both, `README.md` takes precedence. For the other local files, such as directories without those files, Muffy checks only that they exist.

Muffy resolves links in local documents as follows:

- Relative links are relative to the files that contain them. In HTML files, `<base>` elements change the bases of relative links as on websites, and their `href` attributes are resolved in the same way as links. However, a `<base>` element with a `file` URL is an error and does not change the bases of relative links.
- Links starting with `/` are relative to the root directory, which is the directory of the configuration file that `muffy check` starts from, not of the files it extends, or the current directory for the `muffy check-site` subcommand.

These rules resolve links in Markdown files in the same way as GitHub does in repositories. To resolve links starting with `/` as GitHub does, put the configuration file in the root directory of a repository, or run `muffy check-site` there.

Fragments of links to Markdown files must match anchors of headings, or `id` or `name` attributes of HTML elements in them. As on websites, fragments of links to HTML and SVG files must match `id`, `name`, or `xml:id` attributes of elements in them, and Muffy does not check fragments of links to CSS files.

Muffy also validates local documents that local documents link to, recursively. It validates each file once at its real path, with symbolic links resolved, and determines its type from the extension of that path. As on websites, a link that expects a certain type of document, such as a link to a stylesheet, is an error if its target is a local document of another type. Links to files outside the root directory are errors, including ones through symbolic links. So are local roots outside it.

Only relative links and links starting with `/` in local documents can refer to local files. Links with the `file` scheme are always errors in any document, including local documents.

If local documents link to HTML, SVG, or CSS files that a build process generates, such as ones in a `dist` directory, Muffy validates those files too. To skip links to those files, add a site whose `roots` field contains the directory and whose `ignore` option is enabled.

```toml
[sites.build]
roots = ["dist/"]
ignore = true
```

## Durations

Options of durations are strings in a human-readable format, such as `"500ms"`, `"30s"`, `"5m"`, `"1h"`, `"1d"`, and `"1w"`.

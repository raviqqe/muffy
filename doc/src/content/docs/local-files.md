---
title: Local files
description: How to validate local files with Muffy
---

The `roots` field of [a site](/muffy/configuration#site-options) also accepts paths of local files, which are relative to the configuration file that contains them. As with root URLs, Muffy validates those files only in sites with the `recurse` option enabled.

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

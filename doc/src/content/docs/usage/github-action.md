---
title: GitHub Action
description: How to run Muffy as a GitHub Action
---

The [`raviqqe/muffy` action](https://github.com/raviqqe/muffy/blob/main/action.yaml) runs the `muffy check` command in a repository. It can check websites served on `localhost` as well as ones already deployed. Before running the command, it verifies the provenance of its Docker image.

## Usage

Add a step that uses the action to your workflow after building and/or deploying your website.

```yaml
jobs:
  check:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v7
      # Build and/or deploy your website here.
      - uses: raviqqe/muffy@v0.5.0
```

## Inputs

| Name      | Description                                 | Default                    |
| --------- | ------------------------------------------- | -------------------------- |
| `config`  | A configuration file.                       | `muffy.toml`               |
| `image`   | A Docker image to run without verification. | The verified release image |
| `verbose` | Be verbose.                                 | `false`                    |

## Caching

The action caches responses from websites across workflow runs if the persistent cache is enabled in a configuration file.

```toml
[cache]
persistent = true
```

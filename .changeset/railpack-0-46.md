---
default: minor
---

# Railpack v0.46.2

Railpack builds use v0.46.2, up from v0.43.0. A project that names no version of Go, Rust or pnpm now gets Go 1.26, Rust 1.98 or pnpm 12. To keep another version, name it in the project, for example in `mise.toml` or `package.json`.

PHP images turn off `session.upload_progress.enabled`, which protects apps from CVE-2026-109619. A project with its own `php.ini` has to set it there.

The [release notes of Railpack](https://github.com/railwayapp/railpack/releases) list the other changes.

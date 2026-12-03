//! The business base path of a service: `listen.basePath` in its file.
//!
//! Every Another service can live on one public host behind another-edge, each under its own path
//! (`/core`, `/commerce`, `/llm`). The owner's decision of 2026-12-03: every backend service takes a
//! configurable business base path. A service serves its business routes under it and nothing at
//! the old root path (a hard cutover, no alias). The probes (`/healthz`, `/readyz`, `/healthz/ready`),
//! a probes or metrics listener and `/.well-known/api-catalog` stay where they are: the kubelet and
//! the edge reach the pod, not the public path.
//!
//! The default, `/`, serves every route exactly where it was, so a service still works on its own.

use std::fmt;

use axum::Router;

use crate::catalog::CatalogSection;
use crate::config::file::FileError;

/// Why a base path is refused. Each names what is wrong, never the value.
pub const RULE: &str = "expected `/` or a path such as `/openai/v1`: it starts with `/`, does not end with `/`, \
     and each segment is letters, digits, `-`, `_`, `.` or `~` (no empty, `.` or `..` segment)";

/// A checked base path: `/`, or `/a/b` with no trailing `/`.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct BasePath(String);

impl Default for BasePath {
    fn default() -> Self {
        Self::root()
    }
}

impl fmt::Display for BasePath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl BasePath {
    /// `/`: every route where it always was.
    #[must_use]
    pub fn root() -> Self {
        Self("/".to_owned())
    }

    /// Check `raw`. `None` when it breaks [`RULE`].
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        if raw == "/" {
            return Some(Self::root());
        }
        let rest = raw.strip_prefix('/')?;
        let segment_ok = |segment: &str| {
            !segment.is_empty()
                && segment != "."
                && segment != ".."
                && segment
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~'))
        };
        rest.split('/')
            .all(segment_ok)
            .then(|| Self(raw.to_owned()))
    }

    /// The setting at `key` (absent is `/`), or the refusal naming `key`.
    ///
    /// # Errors
    /// When the value breaks [`RULE`].
    pub fn from_setting(key: &str, raw: Option<&str>) -> Result<Self, FileError> {
        match raw {
            None => Ok(Self::root()),
            Some(raw) => Self::parse(raw).ok_or_else(|| FileError::rule(key, RULE)),
        }
    }

    /// The rule of the setting at `key`, for a service's `Rules::rules`.
    #[must_use]
    pub fn rules(key: &str, raw: Option<&str>) -> Vec<FileError> {
        Self::from_setting(key, raw).err().into_iter().collect()
    }

    /// The path, `/` or `/a/b`.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Whether this is `/`.
    #[must_use]
    pub fn is_root(&self) -> bool {
        self.0 == "/"
    }

    /// `path` (which starts with `/`) under this base path: `/login` under `/idp` is `/idp/login`,
    /// under `/` it is `/login`.
    #[must_use]
    pub fn join(&self, path: &str) -> String {
        if self.is_root() {
            path.to_owned()
        } else if path == "/" {
            self.0.clone()
        } else {
            format!("{}{path}", self.0)
        }
    }

    /// `business` served under this base path. At `/` it is returned as it is; otherwise nothing of
    /// it answers at its old path. A handler inside sees the path without the prefix; axum's
    /// `OriginalUri` keeps the one the client sent.
    pub fn nest<S>(&self, business: Router<S>) -> Router<S>
    where
        S: Clone + Send + Sync + 'static,
    {
        if self.is_root() {
            business
        } else {
            Router::new().nest(&self.0, business)
        }
    }

    /// `section` with its business links under this base path: a `/path` anchor, `serviceDesc`,
    /// `serviceDoc` and `serviceMeta` get the prefix. A `status` link and `catalogs` do not: the
    /// probes and the well-known paths do not move. An absolute URL is left as written.
    #[must_use]
    pub fn catalog(&self, section: &CatalogSection) -> CatalogSection {
        if self.is_root() {
            return section.clone();
        }
        let relative = |href: &str| href.starts_with('/') && !href.starts_with("//");
        let prefix = |href: &mut String| {
            if relative(href) {
                *href = self.join(href);
            }
        };
        let mut inner = section.0.clone();
        for api in &mut inner.apis {
            prefix(&mut api.anchor);
            for link in api
                .service_desc
                .iter_mut()
                .chain(api.service_doc.iter_mut())
                .chain(api.service_meta.iter_mut())
            {
                prefix(&mut link.href);
            }
        }
        CatalogSection(inner)
    }
}

#[cfg(test)]
mod tests {
    use super::BasePath;

    #[test]
    fn accepts_root_and_clean_paths() {
        for good in ["/", "/core", "/openai/v1", "/a-b/c_d/e.f~g"] {
            assert_eq!(BasePath::parse(good).unwrap().as_str(), good, "{good}");
        }
    }

    #[test]
    fn refuses_anything_else() {
        for bad in [
            "",
            "bff",
            "/core/",
            "//",
            "//core",
            "/a//b",
            "/./a",
            "/a/..",
            "/a?b",
            "/a#b",
            "/a b",
            "/%2e",
            "https://x/a",
        ] {
            assert!(BasePath::parse(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn joins_paths() {
        let root = BasePath::root();
        assert_eq!(root.join("/login"), "/login");
        let base = BasePath::parse("/idp").unwrap();
        assert_eq!(base.join("/login"), "/idp/login");
        assert_eq!(base.join("/"), "/idp");
    }
}

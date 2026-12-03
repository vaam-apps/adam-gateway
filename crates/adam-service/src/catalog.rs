//! `GET` and `HEAD /.well-known/api-catalog`, the one catalogue every Another backend serves (ADR-0070,
//! RFC 9727). The shape is fixed once, in `docs/api-catalog.md`. The code that makes it is
//! the `cratestack-catalog` crate (ADR-0070, amended 2026-12-02); this module is the seam between
//! that crate and this repository's configuration files.
//!
//! A service writes a `catalog:` block in its YAML file ([`CatalogSection`]) and gets a [`Catalog`]
//! from [`CatalogSection::build`]: the whole answer, built once at start. [`Catalog::router`] is the
//! route for an axum service. A service that does not use axum (another-edge) calls
//! [`Catalog::response`] with the method and the request's headers.
//!
//! What this module adds to the crate, and nothing more:
//! - [`CatalogSection`] wraps the crate's section so the file loader can check its shape against a
//!   JSON Schema (the crate carries none) and so its refusals are [`FileError`]s, like every other
//!   rule of the configuration.
//! - [`testing`] (feature `testing`): the golden-file helpers the services' tests share.

use std::ops::Deref;

use schemars::JsonSchema;
use serde::Deserialize;

pub use cratestack_catalog::{
    ApiSection, Catalog, CatalogError, CatalogErrors, DEFAULT_MAX_AGE_SECS, INTERNAL_SEGMENTS,
    LinkSection, MAX_AGE_LIMIT_SECS, MAX_TITLE_CHARS, MEDIA_TYPE, PROFILE, Rule, WELL_KNOWN_PATH,
};

use crate::config::file::FileError;

/// `catalog`: what a service publishes at `/.well-known/api-catalog`.
///
/// The keys, the rules and the document are the crate's ([`cratestack_catalog::CatalogSection`],
/// reachable through `Deref` and the public field). The wrapper only changes how a refusal is
/// reported and what the file's JSON Schema says.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(transparent)]
#[schemars(with = "schema::CatalogSection")]
pub struct CatalogSection(pub cratestack_catalog::CatalogSection);

impl Deref for CatalogSection {
    type Target = cratestack_catalog::CatalogSection;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl From<cratestack_catalog::CatalogSection> for CatalogSection {
    fn from(section: cratestack_catalog::CatalogSection) -> Self {
        Self(section)
    }
}

impl From<CatalogError> for FileError {
    /// The refusal keeps its key and its fixed sentence, never the value.
    fn from(error: CatalogError) -> Self {
        Self::rule(error.key(), error.rule().to_string())
    }
}

impl CatalogSection {
    /// A section with a `baseUrl` and its APIs, every other key at its default. For tests and
    /// for a service that builds its block in code.
    #[must_use]
    pub fn new(base_url: impl Into<String>, apis: Vec<ApiSection>) -> Self {
        Self(cratestack_catalog::CatalogSection {
            base_url: base_url.into(),
            apis,
            ..cratestack_catalog::CatalogSection::default()
        })
    }

    /// The rules of this section, under `prefix` (`catalog`): add them to the service's
    /// `Rules::rules`. [`Self::build`] runs the same rules.
    #[must_use]
    pub fn rules(&self, prefix: &str) -> Vec<FileError> {
        self.0
            .rules(prefix)
            .into_iter()
            .map(FileError::from)
            .collect()
    }

    /// Check the section and build the answer, under the key `catalog`.
    ///
    /// # Errors
    /// Every rule the section breaks, each naming its key under `catalog`.
    pub fn build(&self) -> Result<Catalog, Vec<FileError>> {
        self.build_at("catalog")
    }

    /// [`Self::build`] for a section that is not at `catalog` in the file.
    ///
    /// # Errors
    /// Every rule the section breaks, each naming its key under `prefix`.
    pub fn build_at(&self, prefix: &str) -> Result<Catalog, Vec<FileError>> {
        Catalog::from_section_at(&self.0, prefix)
            .map_err(|errors| errors.into_iter().map(FileError::from).collect())
    }
}

/// The shape of the block as the file's JSON Schema sees it. `cratestack-catalog` derives no
/// schema, so this mirrors its section; `tests/catalog.rs` proves the two accept the same keys.
mod schema {
    use schemars::JsonSchema;
    use serde::Deserialize;

    #[derive(Deserialize, JsonSchema)]
    #[serde(deny_unknown_fields, rename_all = "camelCase")]
    #[allow(dead_code)]
    pub struct CatalogSection {
        /// The public origin of this service: `https://host[:port]`, no path.
        base_url: String,
        /// The APIs this service exposes, one entry for each version of each. At least one.
        apis: Vec<ApiSection>,
        /// Other catalogues this one points to: an absolute URL, or a `/path` on `baseUrl`.
        #[serde(default)]
        catalogs: Vec<String>,
        /// Seconds a client may keep the answer (default 300, at most 86400).
        max_age_secs: Option<u64>,
    }

    #[derive(Deserialize, JsonSchema)]
    #[serde(deny_unknown_fields, rename_all = "camelCase")]
    #[allow(dead_code)]
    pub struct ApiSection {
        /// The API's root: an absolute URL, or a `/path` on `baseUrl`.
        anchor: String,
        /// A short name a person reads (1 to 120 characters).
        title: String,
        /// `service-desc`: the machine-readable description of the API.
        #[serde(default)]
        service_desc: Vec<LinkSection>,
        /// `service-doc`: the documentation a person reads.
        #[serde(default)]
        service_doc: Vec<LinkSection>,
        /// `status`: the API's health. Required.
        status: Vec<LinkSection>,
        /// `service-meta`: other machine-readable metadata about the API.
        #[serde(default)]
        service_meta: Vec<LinkSection>,
    }

    #[derive(Deserialize, JsonSchema)]
    #[serde(deny_unknown_fields, rename_all = "camelCase")]
    #[allow(dead_code)]
    pub struct LinkSection {
        /// An absolute URL, or a `/path` on `baseUrl`.
        href: String,
        /// The media type of the target, if known.
        #[serde(rename = "type")]
        media_type: Option<String>,
        /// A short label for the link.
        title: Option<String>,
    }
}

/// Helpers for a service's own tests: the golden file and the chart's default block.
#[cfg(feature = "testing")]
pub mod testing {
    use std::path::Path;

    use super::{Catalog, CatalogSection};

    /// The `config.catalog` block of a chart's `values.yaml`: what a deployment serves when it
    /// overrides nothing.
    ///
    /// # Panics
    /// When the file or the block is missing or does not parse: a test failure.
    #[must_use]
    #[allow(clippy::unwrap_used, clippy::expect_used)]
    pub fn chart_section(values: &Path) -> CatalogSection {
        let text = std::fs::read_to_string(values).expect("the chart's values.yaml is readable");
        let yaml: serde_yaml_ng::Value =
            serde_yaml_ng::from_str(&text).expect("the chart's values.yaml is YAML");
        let block = yaml
            .get("config")
            .and_then(|config| config.get("catalog"))
            .expect("the chart's values.yaml has `config.catalog`")
            .clone();
        serde_yaml_ng::from_value(block).expect("`config.catalog` has the catalogue's shape")
    }

    /// Compare the served document with the golden JSON at `golden`; `BLESS=1` rewrites the file.
    ///
    /// # Panics
    /// When the document differs from the golden file: a test failure.
    #[allow(clippy::unwrap_used, clippy::expect_used)]
    pub fn assert_golden(catalog: &Catalog, golden: &Path) {
        let served: serde_json::Value =
            serde_json::from_slice(catalog.body()).expect("the catalogue is JSON");
        if std::env::var_os("BLESS").is_some() {
            let mut text = serde_json::to_string_pretty(&served).expect("pretty JSON");
            text.push('\n');
            std::fs::create_dir_all(golden.parent().expect("a parent directory")).expect("mkdir");
            std::fs::write(golden, text).expect("write the golden file");
        }
        let text = std::fs::read_to_string(golden)
            .expect("the golden file exists (run the test with BLESS=1 to write it)");
        let expected: serde_json::Value = serde_json::from_str(&text).expect("golden is JSON");
        assert_eq!(
            served,
            expected,
            "the catalogue differs from {} (BLESS=1 rewrites it)",
            golden.display()
        );
    }
}

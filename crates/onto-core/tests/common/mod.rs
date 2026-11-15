//! PostgreSQL for integration tests. They run when `ONTO_TEST_DATABASE_URL`
//! or `DATABASE_URL` is set (`make db-up` starts one on port 5441) and are
//! skipped otherwise. Every test gets a tenant schema of its own, dropped
//! when the [`TestTenant`] goes away.
#![allow(dead_code)]

use std::sync::Arc;

use onto_core::schema::{PACKAGES, builtin_package};
use onto_core::store::{PgOptions, PgStore};
use onto_core::{Ontology, OntologyOptions, Schema};

/// The compositions of built-in packages the tests cover: the default
/// layerings, every package that loads on its own, and every industry pack
/// on enterprise, one at a time and all together (lint checks each is free
/// of errors; the schema language round-trips each).
pub fn package_combos() -> Vec<Vec<&'static str>> {
    let mut combos: Vec<Vec<&'static str>> = vec![
        vec!["enterprise"],
        vec!["nexc-execution"],
        vec!["enterprise", "nexc-execution"],
        vec!["enterprise", "data-catalog"],
        vec!["enterprise", "data-catalog", "code"],
        vec!["enterprise", "data-catalog", "code", "nexc-execution"],
        // builtin:code-graph, opted in after the default layers.
        vec!["enterprise", "data-catalog", "code", "code-graph"],
    ];
    // Packages that also load on their own are covered on their own;
    // industry packs layer on enterprise, so they are covered there.
    for (name, text) in PACKAGES {
        if Schema::from_toml(text).is_ok() && !combos.iter().any(|c| c == &[*name]) {
            combos.push(vec![name]);
        }
    }
    let packs: Vec<&'static str> = onto_core::packs::REGISTRY.iter().map(|(id, _, _)| *id).collect();
    for id in &packs {
        combos.push(vec!["enterprise", id]);
    }
    combos.push([&["enterprise"][..], &packs].concat());
    combos
}

/// The built-in packages `names`, layered in order on the empty schema.
pub fn layered(names: &[&str]) -> Schema {
    let mut s = Schema::empty();
    for n in names {
        s.extend_toml(builtin_package(n).unwrap()).unwrap_or_else(|e| panic!("{names:?}: {e}"));
    }
    s
}

pub fn database_url() -> Option<String> {
    ["ONTO_TEST_DATABASE_URL", "DATABASE_URL"]
        .iter()
        .find_map(|v| std::env::var(v).ok().filter(|u| !u.trim().is_empty()))
}

pub struct TestTenant {
    pub url: String,
    pub tenant: String,
}

impl TestTenant {
    /// A fresh tenant, or `None` (and a note) when no test database is set.
    pub fn new(test: &str) -> Option<Self> {
        let Some(url) = database_url() else {
            eprintln!("skipped {test}: set DATABASE_URL (or ONTO_TEST_DATABASE_URL) to run PostgreSQL tests");
            return None;
        };
        let tenant = format!("test_{test}_{}", &onto_core::time::new_id("x")[2..12]);
        Some(Self { url, tenant })
    }

    pub fn store(&self) -> PgStore {
        PgStore::connect(&self.url, &self.tenant, PgOptions::default()).expect("connect to the test database")
    }

    pub fn open(&self, schema: Schema, opts: OntologyOptions) -> Ontology {
        Ontology::open(schema, Arc::new(self.store()), opts).expect("open the test tenant")
    }
}

impl Drop for TestTenant {
    fn drop(&mut self) {
        if let Ok(store) = PgStore::connect(&self.url, &self.tenant, PgOptions { listen: false, ..Default::default() })
        {
            let _ = store.drop_tenant();
        }
    }
}

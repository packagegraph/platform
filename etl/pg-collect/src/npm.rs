use crate::cached_fetch::CachedFetcher;
use crate::emit::rdf::write_package_identity;
use crate::fetch_error::FetchError;
use crate::http_cache::HttpCache;
use crate::http_transport::{HttpTransport, StatsSnapshot};
use crate::ntriples::{bnode_id, NTriplesWriter};
use crate::sparql::{SparqlAuth, SparqlBackend};
use crate::uris::*;
use serde::Deserialize;
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::File;
use std::io::{BufRead, BufReader, Result};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::Duration;

/// Default number of worker threads used to fetch npm packages in parallel.
///
/// The work is network-bound: registry.npmjs.org serves package documents
/// from a CDN, so a request spends almost all of its time on the wire.
pub const DEFAULT_FETCH_THREADS: usize = 32;

/// Shared BFS state for parallel npm collection, guarded by a single mutex.
///
/// Every field that workers read or mutate lives here so a single lock
/// serializes all shared access. The expensive part -- the HTTP fetch and
/// rendering the triples -- runs outside the lock, so workers only contend
/// briefly to pop work and to commit triples/dependencies.
struct CollectState {
    queue: VecDeque<String>,
    visited: HashSet<String>,
    depth_map: HashMap<String, u32>,
    writer: NTriplesWriter,
    total_packages: usize,
    total_triples: usize,
    total_to_visit: usize,
    /// Workers that have popped an item and may still enqueue dependencies.
    /// The BFS is done only when the queue is empty AND this reaches zero.
    active_workers: usize,
    /// Set once the max_packages limit is hit, telling every worker to stop.
    stop: bool,
    /// First triple-writing error, if any -- propagated after the pool drains.
    write_error: Option<std::io::Error>,
}

pub struct NpmCollector {
    transport: HttpTransport,
    registry_url: String,
    http_cache: Option<HttpCache>,
    cache_ttl_hours: u64,
    threads: usize,
    stats: FetchStats,
    pub graph_uri: Option<String>,
}

/// Where each package document came from, reported at the end of a run.
#[derive(Debug, Default)]
struct FetchStats {
    /// Answered by the cache within its TTL, or revalidated with a 304.
    cache_hits: AtomicUsize,
    /// Required a request that returned a body.
    network: AtomicUsize,
}

// The registry stores whatever each publish sent, back to 2010, and one
// document holds every version. Fields old packages wrote in another shape
// are read leniently, so that one odd version does not lose the package.

#[derive(Debug, Deserialize)]
struct NpmPackageDoc {
    name: String,
    #[serde(default, deserialize_with = "lenient_string")]
    description: Option<String>,
    #[serde(default, deserialize_with = "lenient_license")]
    license: Option<String>,
    #[serde(default, deserialize_with = "lenient_string")]
    homepage: Option<String>,
    #[serde(rename = "dist-tags")]
    dist_tags: Option<HashMap<String, String>>,
    versions: Option<HashMap<String, NpmVersion>>,
}

#[derive(Debug, Deserialize)]
struct NpmVersion {
    #[serde(default, deserialize_with = "lenient_deps")]
    dependencies: Option<HashMap<String, String>>,
    #[serde(rename = "devDependencies", default, deserialize_with = "lenient_deps")]
    dev_dependencies: Option<HashMap<String, String>>,
    #[serde(rename = "peerDependencies", default, deserialize_with = "lenient_deps")]
    peer_dependencies: Option<HashMap<String, String>>,
    #[serde(rename = "optionalDependencies", default, deserialize_with = "lenient_deps")]
    optional_dependencies: Option<HashMap<String, String>>,
    dist: Option<NpmDist>,
}

/// A string, or nothing when the field holds anything else.
fn lenient_string<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> std::result::Result<Option<String>, D::Error> {
    Ok(match serde_json::Value::deserialize(d)? {
        serde_json::Value::String(s) => Some(s),
        _ => None,
    })
}

/// An SPDX string, or the `type` of the legacy `{"type": "MIT", "url": ...}`
/// object form.
fn lenient_license<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> std::result::Result<Option<String>, D::Error> {
    Ok(match serde_json::Value::deserialize(d)? {
        serde_json::Value::String(s) => Some(s),
        serde_json::Value::Object(o) => o.get("type").and_then(|t| t.as_str()).map(String::from),
        _ => None,
    })
}

/// A dependency map, keeping only entries whose value is a spec string.
/// Some early publishes wrote a resolved tree (`{"version": ..., "dependencies": ...}`)
/// or an array in its place.
fn lenient_deps<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> std::result::Result<Option<HashMap<String, String>>, D::Error> {
    Ok(match serde_json::Value::deserialize(d)? {
        serde_json::Value::Object(o) => Some(
            o.into_iter()
                .filter_map(|(k, v)| match v {
                    serde_json::Value::String(s) => Some((k, s)),
                    _ => None,
                })
                .collect(),
        ),
        _ => None,
    })
}

#[derive(Debug, Deserialize)]
struct NpmDist {
    shasum: Option<String>,
    integrity: Option<String>,
}

/// Outcome of a package fetch, tracking whether the network was hit.
struct NpmOutcome {
    was_network_hit: bool,
    result: std::result::Result<NpmPackageDoc, FetchError>,
}

impl NpmPackageDoc {
    /// The `latest` dist-tag, which is the version the collector describes.
    fn latest_version(&self) -> &str {
        self.dist_tags
            .as_ref()
            .and_then(|tags| tags.get("latest"))
            .map(|s| s.as_str())
            .unwrap_or("unknown")
    }

    /// Registry packages the latest version needs installed: its
    /// `dependencies` and `optionalDependencies`, which is what `npm install`
    /// fetches for a consumer. Dev dependencies are only installed in the
    /// package's own checkout, and peer dependencies are the consumer's to
    /// provide, so neither is followed (both are still emitted as edges).
    ///
    /// Only specs resolved from the registry are followed: a `file:`, git or
    /// tarball spec says the package comes from somewhere else.
    fn spider_targets(&self) -> Vec<String> {
        let Some(ver) = self
            .versions
            .as_ref()
            .and_then(|v| v.get(self.latest_version()))
        else {
            return Vec::new();
        };
        let mut names = Vec::new();
        for deps in [&ver.dependencies, &ver.optional_dependencies]
            .into_iter()
            .flatten()
        {
            for (key, raw_spec) in deps {
                let spec = NpmSpec::classify(raw_spec);
                if spec.semver_range().is_none() {
                    continue;
                }
                let name = spec.registry_name().unwrap_or(key.as_str());
                if !name.is_empty() {
                    names.push(name.to_string());
                }
            }
        }
        names.sort();
        names.dedup();
        names
    }
}

impl NpmCollector {
    pub fn new(registry_url: String) -> Self {
        Self {
            transport: HttpTransport::new(),
            registry_url,
            http_cache: None,
            cache_ttl_hours: 24,
            threads: DEFAULT_FETCH_THREADS,
            stats: FetchStats::default(),
            graph_uri: None,
        }
    }

    pub fn with_graph(mut self, graph_uri: Option<String>) -> Self {
        self.graph_uri = graph_uri;
        self
    }

    /// Override the transport, for tests that need fast retries.
    pub fn with_transport(mut self, transport: HttpTransport) -> Self {
        self.transport = transport;
        self
    }

    /// Number of parallel fetch workers (at least one).
    pub fn with_threads(mut self, threads: usize) -> Self {
        self.threads = threads.max(1);
        self
    }

    /// Enable HTTP response caching in the given directory.
    pub fn with_cache(mut self, cache_dir: &str) -> Result<Self> {
        self.http_cache = Some(HttpCache::new(cache_dir, "npm")?);
        Ok(self)
    }

    /// Set cache TTL for successful responses (in hours). Past it, a cached
    /// document is revalidated with a conditional request (ETag).
    pub fn with_cache_ttl_hours(mut self, hours: u64) -> Self {
        self.cache_ttl_hours = hours;
        self
    }

    /// One-line fetch summary for the end of a run.
    pub fn transport_stats(&self) -> StatsSnapshot {
        self.transport.stats()
    }

    pub fn collect_discover(
        &self,
        endpoint: &str,
        auth: &SparqlAuth,
        backend: SparqlBackend,
        max_depth: u32,
        max_packages: usize,
        output_path: &str,
    ) -> Result<(usize, usize)> {
        let names = crate::seed::discover_by_ecosystem(endpoint, "npm", auth, backend.clone())?;
        let seed_path = "/tmp/seed-npm-discover.txt";
        std::fs::write(seed_path, names.join("\n"))?;
        self.collect(seed_path, max_depth, max_packages, output_path)
    }

    /// Collect the seed packages and, breadth first, the registry packages
    /// they depend on, up to `max_depth` hops and `max_packages` packages.
    pub fn collect(
        &self,
        packages_file: &str,
        max_depth: u32,
        max_packages: usize,
        output_path: &str,
    ) -> Result<(usize, usize)> {
        let file = File::create(output_path)?;
        let mut writer = NTriplesWriter::new_maybe_graph(file, self.graph_uri.as_deref());

        self.emit_distribution_metadata(&mut writer)?;

        let cached_fetcher = self.http_cache.as_ref().map(|cache| {
            CachedFetcher::new(
                cache.clone(),
                Duration::from_secs(3600), // 1h negative TTL for 404s
                false,
            )
        });

        let seeds = read_seed_file(packages_file)?;
        eprintln!("Loaded {} seed packages", seeds.len());
        eprintln!(
            "Spider config: max_depth={}, max_packages={}, threads={}",
            max_depth, max_packages, self.threads
        );

        // BFS state, all guarded by a single mutex. Seeds start at depth 0.
        let queue: VecDeque<String> = seeds.into_iter().collect();
        let depth_map: HashMap<String, u32> = queue.iter().map(|n| (n.clone(), 0)).collect();
        let total_to_visit = queue.len();

        let state = Mutex::new(CollectState {
            queue,
            visited: HashSet::new(),
            depth_map,
            writer,
            total_packages: 0,
            total_triples: 0,
            total_to_visit,
            active_workers: 0,
            stop: false,
            write_error: None,
        });
        // Signalled whenever new work is enqueued or a worker goes idle, so
        // blocked workers can re-check for work or termination.
        let idle = Condvar::new();

        // `broadcast` blocks until every worker returns, so the closure may
        // borrow `state`, `idle`, `self` and `cached_fetcher` off the stack.
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(self.threads)
            .build()
            .map_err(std::io::Error::other)?;
        pool.broadcast(|_ctx| {
            self.fetch_worker(max_depth, max_packages, &cached_fetcher, &state, &idle);
        });

        let state = state.into_inner().unwrap();
        if let Some(e) = state.write_error {
            return Err(e);
        }
        let mut writer = state.writer;

        eprintln!(
            "Collected {} packages ({} total in graph)",
            state.total_packages,
            state.visited.len()
        );
        eprintln!(
            "Sources: {} from cache, {} fetched; {}",
            self.stats.cache_hits.load(Ordering::Relaxed),
            self.stats.network.load(Ordering::Relaxed),
            self.transport.stats()
        );
        writer.flush()?;
        Ok((state.total_packages, state.total_triples))
    }

    /// One parallel fetch worker: pop a package under the lock, fetch and
    /// render it outside the lock, then commit its triples and enqueue its
    /// dependencies under the lock. Returns when the BFS is exhausted or
    /// stopped.
    fn fetch_worker(
        &self,
        max_depth: u32,
        max_packages: usize,
        cached_fetcher: &Option<CachedFetcher>,
        state: &Mutex<CollectState>,
        idle: &Condvar,
    ) {
        loop {
            // ── Acquire work (or exit) under the lock ──────────────────
            let (name, depth) = {
                let mut st = state.lock().unwrap();
                let name = loop {
                    if st.stop {
                        return;
                    }
                    if let Some(name) = st.queue.pop_front() {
                        break name;
                    }
                    // Queue empty: if no other worker might enqueue more,
                    // we're done -- wake the others so they exit too.
                    if st.active_workers == 0 {
                        idle.notify_all();
                        return;
                    }
                    st = idle.wait(st).unwrap();
                };

                // Skip already-processed names without counting as work.
                if !st.visited.insert(name.clone()) {
                    continue;
                }
                if st.visited.len() > max_packages {
                    eprintln!("Reached max_packages limit ({})", max_packages);
                    st.stop = true;
                    idle.notify_all();
                    return;
                }

                st.active_workers += 1;

                let depth = *st.depth_map.get(&name).unwrap_or(&0);
                if st.visited.len() % 500 == 0 {
                    eprintln!(
                        "Progress: {}/{} packages (depth {})",
                        st.visited.len(),
                        st.total_to_visit,
                        depth
                    );
                }
                (name, depth)
            };

            // ── Fetch and render outside the lock (the parallel part) ──
            // Each package is rendered into its own in-memory part, so the
            // lock only covers appending finished bytes to the output file.
            let outcome = self.fetch_package_counted(&name, cached_fetcher);
            let rendered = outcome.result.map(|pkg| {
                let mut part = state.lock().unwrap().writer.part();
                let emitted = self.emit_package_triples(&mut part, &pkg);
                (part, emitted, pkg.spider_targets())
            });

            // ── Commit results under the lock ──────────────────────────
            let mut st = state.lock().unwrap();
            match rendered {
                Ok((part, emitted, dep_names)) => {
                    let st = &mut *st;
                    let committed = emitted.and_then(|n| {
                        let duplicates = st.writer.absorb(part)?;
                        Ok(n - duplicates)
                    });
                    match committed {
                        Ok(pkg_triples) => {
                            st.total_triples += pkg_triples;
                            st.total_packages += 1;

                            if depth < max_depth {
                                for dep_name in dep_names {
                                    if !st.visited.contains(&dep_name)
                                        && !st.depth_map.contains_key(&dep_name)
                                    {
                                        st.depth_map.insert(dep_name.clone(), depth + 1);
                                        st.queue.push_back(dep_name);
                                        st.total_to_visit += 1;
                                        idle.notify_one();
                                    }
                                }
                            }
                        }
                        Err(e) => {
                            // Persist the first write error and stop the run.
                            if st.write_error.is_none() {
                                st.write_error = Some(e);
                            }
                            st.stop = true;
                            st.active_workers -= 1;
                            idle.notify_all();
                            return;
                        }
                    }
                }
                Err(e) => eprintln!("  Error fetching {}: {}", name, e),
            }

            st.active_workers -= 1;
            // If we just went idle and the queue is empty, other blocked
            // workers may now need to terminate.
            if st.queue.is_empty() {
                idle.notify_all();
            }
        }
    }

    fn emit_distribution_metadata(&self, writer: &mut NTriplesWriter) -> Result<usize> {
        let dist_uri = distro_uri("npm");
        let rel_uri = release_uri("npm", "registry");
        let mut triples = 0;

        writer.write_triple(&dist_uri, RDF_TYPE, &format!("{PKG}Distribution"))?;
        writer.write_literal(&dist_uri, &format!("{PKG}projectName"), "NPM Registry")?;
        triples += 2;

        writer.write_triple(&rel_uri, RDF_TYPE, &format!("{PKG}DistributionRelease"))?;
        writer.write_literal(&rel_uri, &format!("{PKG}releaseCodename"), "registry")?;
        writer.write_triple(&rel_uri, &format!("{PKG}partOfDistribution"), &dist_uri)?;
        triples += 3;

        Ok(triples)
    }

    /// Fetch a package and count where it came from.
    fn fetch_package_counted(&self, name: &str, cached: &Option<CachedFetcher>) -> NpmOutcome {
        let outcome = self.fetch_package(name, cached);
        let counter = if outcome.was_network_hit {
            &self.stats.network
        } else {
            &self.stats.cache_hits
        };
        counter.fetch_add(1, Ordering::Relaxed);
        outcome
    }

    /// Fetch one package document, through the cache when there is one.
    ///
    /// Within the TTL a cached document is used as is; past it, it is
    /// revalidated with `If-None-Match`, and a 304 costs no body. Retry,
    /// backoff, `Retry-After` and per-host pacing live in `HttpTransport`.
    fn fetch_package(&self, name: &str, cached: &Option<CachedFetcher>) -> NpmOutcome {
        let url = format!("{}/{}", self.registry_url, name);
        let ttl = Duration::from_secs(self.cache_ttl_hours * 3600);

        // The validator has to parse the body anyway, so keep what it parsed
        // instead of parsing a multi-megabyte document a second time. The
        // fetcher returns the body it validated last, so the slot always
        // holds the parse of the body that comes back.
        let parsed: std::cell::RefCell<Option<NpmPackageDoc>> = std::cell::RefCell::new(None);
        let validator = |body: &[u8]| -> std::result::Result<(), String> {
            match serde_json::from_slice::<NpmPackageDoc>(body) {
                Ok(doc) => {
                    *parsed.borrow_mut() = Some(doc);
                    Ok(())
                }
                Err(e) => Err(e.to_string()),
            }
        };
        let parse = |bytes: &[u8]| {
            serde_json::from_slice::<NpmPackageDoc>(bytes).map_err(|e| FetchError::Parse {
                url: url.clone(),
                detail: e.to_string(),
            })
        };

        if let Some(fetcher) = cached {
            let outcome = fetcher.fetch(&url, Some(ttl), &validator, |req_url, etag| {
                self.transport.get(req_url, etag)
            });
            NpmOutcome {
                was_network_hit: outcome.was_network_hit,
                result: outcome.result.and_then(|bytes| match parsed.take() {
                    Some(doc) => Ok(doc),
                    None => parse(&bytes),
                }),
            }
        } else {
            NpmOutcome {
                was_network_hit: true,
                result: self.transport.get(&url, None).and_then(|response| {
                    match response.status {
                        200 => parse(&response.bytes),
                        404 => Err(FetchError::NotFound { url: url.clone() }),
                        status => Err(FetchError::HttpStatus {
                            url: url.clone(),
                            status,
                            body: None,
                        }),
                    }
                }),
            }
        }
    }

    fn emit_package_triples<W: std::io::Write>(
        &self,
        writer: &mut NTriplesWriter<W>,
        pkg: &NpmPackageDoc,
    ) -> Result<usize> {
        let version = pkg.latest_version();

        let pkg_uri = package_uri("npm", "registry", "any", &pkg.name, version);
        let identity_uri = package_identity_uri("npm", "registry", "any", &pkg.name);
        let mut triples = 0;

        // Dual typing
        writer.write_triple(&pkg_uri, RDF_TYPE, &format!("{PKG}Package"))?;
        writer.write_triple(&pkg_uri, RDF_TYPE, &format!("{NPM}NpmPackage"))?;
        triples += 2;

        // Identity
        triples += write_package_identity(writer, &identity_uri, &pkg.name)?;
        // identityName + rdfs:label, not packageName: see
        // emit::rdf::write_package_identity for why.
        writer.write_triple(&pkg_uri, &format!("{PKG}isVersionOf"), &identity_uri)?;
        triples += 1;

        writer.write_literal(&pkg_uri, &format!("{PKG}packageName"), &pkg.name)?;
        triples += 1;

        // Version
        let ver_uri = version_uri("npm", "registry", &pkg.name, version);
        writer.write_triple(&ver_uri, RDF_TYPE, &format!("{PKG}Version"))?;
        writer.write_literal(&ver_uri, &format!("{PKG}versionString"), version)?;
        writer.write_triple(&pkg_uri, &format!("{PKG}hasVersion"), &ver_uri)?;
        triples += 3;

        // Distribution
        let dist_uri = distro_uri("npm");
        writer.write_triple(&pkg_uri, &format!("{PKG}partOfDistribution"), &dist_uri)?;
        triples += 1;

        // Optional properties
        if let Some(desc) = &pkg.description {
            writer.write_literal(&pkg_uri, &format!("{PKG}description"), desc)?;
            triples += 1;
        }
        if let Some(homepage) = &pkg.homepage {
            writer.write_literal(&pkg_uri, &format!("{PKG}homepage"), homepage)?;
            triples += 1;
        }
        if let Some(license) = &pkg.license {
            writer.write_literal(&pkg_uri, &format!("{PKG}licenseName"), license)?;
            triples += 1;
            // License entity (SPDX)
            let license_uri = crate::uris::spdx_license_uri(license);
            writer.write_triple(&pkg_uri, &format!("{PKG}hasLicense"), &license_uri)?;
            writer.write_triple(&license_uri, RDF_TYPE, &format!("{PKG}License"))?;
            triples += 2;
        }

        // Dependencies from the latest version
        if let Some(versions) = &pkg.versions {
            if let Some(ver_data) = versions.get(version) {
                if let Some(deps) = &ver_data.dependencies {
                    triples += self.emit_npm_deps(writer, &pkg_uri, deps, "depends")?;
                }
                // Parsed but never emitted until now (#45). They inflate
                // reverse-dependency counts, because enrich_revdeps counts
                // pkg:directlyDependsOn without filtering by dependency type
                // -- but they are real edges, and a dependency graph that
                // omits what was present at build time answers build-
                // provenance and supply-chain questions wrongly. dep_type_uri
                // already routes "dev_depends" to buildDependsOn, so they
                // remain distinguishable from runtime edges.
                if let Some(deps) = &ver_data.dev_dependencies {
                    triples += self.emit_npm_deps(writer, &pkg_uri, deps, "dev_depends")?;
                }
                if let Some(deps) = &ver_data.peer_dependencies {
                    triples += self.emit_npm_deps(writer, &pkg_uri, deps, "peer_depends")?;
                }
                if let Some(deps) = &ver_data.optional_dependencies {
                    triples += self.emit_npm_deps(writer, &pkg_uri, deps, "optional_depends")?;
                }

                // Integrity hash
                if let Some(dist) = &ver_data.dist {
                    if let Some(integrity) = &dist.integrity {
                        writer.write_literal(&pkg_uri, &format!("{NPM}integrity"), integrity)?;
                        triples += 1;
                    }
                    if let Some(shasum) = &dist.shasum {
                        writer.write_literal(&pkg_uri, &format!("{NPM}shasum"), shasum)?;
                        triples += 1;
                    }
                }
            }
        }

        Ok(triples)
    }

    fn emit_npm_deps<W: std::io::Write>(
        &self,
        writer: &mut NTriplesWriter<W>,
        pkg_uri: &str,
        deps: &HashMap<String, String>,
        dep_type: &str,
    ) -> Result<usize> {
        let mut triples = 0;
        for (dep_key, raw_spec) in deps {
            let spec = NpmSpec::classify(raw_spec);

            // For every spec form but an alias, the map key IS the registry
            // package name -- `"lodash": "git+https://.../lodash"` still
            // depends on lodash, it just says where to get it from. Only
            // `npm:` renames the package, and only there does the key point
            // at something that was never published (#41).
            let target_name = spec.registry_name().unwrap_or(dep_key.as_str());
            let target_uri = package_identity_uri("npm", "registry", "any", target_name);

            writer.write_triple(pkg_uri, &format!("{PKG}directlyDependsOn"), &target_uri)?;
            triples += 1;

            // Keyed by the map key, not the target: a package may alias the
            // same target twice under different local names.
            let bnode = bnode_id(dep_type, &format!("{}-{}", pkg_uri, dep_key));
            writer.write_bnode_object(pkg_uri, &format!("{PKG}hasDependency"), &bnode)?;
            writer.write_bnode_subject(&bnode, RDF_TYPE, &format!("{PKG}Dependency"))?;
            writer.write_bnode_subject(&bnode, &format!("{PKG}dependencyTarget"), &target_uri)?;
            writer.write_bnode_subject(
                &bnode,
                &format!("{PKG}dependencyType"),
                &dep_type_uri(dep_type),
            )?;
            triples += 4;

            // A constraint is emitted only where the spec really is a version
            // range. Labelling "file:../local" or "git+ssh://..." as semver
            // does not merely mislead: a consumer doing semver arithmetic on
            // it either fails to parse or parses a prefix and is confidently
            // wrong.
            match spec.semver_range() {
                Some(range) if !range.is_empty() => {
                    let cb = bnode_id("constraint", &format!("{}-{}", pkg_uri, dep_key));
                    writer.write_bnode_to_bnode(
                        &bnode,
                        &format!("{PKG}hasVersionConstraint"),
                        &cb,
                    )?;
                    writer.write_bnode_subject(
                        &cb,
                        RDF_TYPE,
                        &format!("{PKG}VersionConstraint"),
                    )?;
                    writer.write_bnode_literal(
                        &cb,
                        &format!("{PKG}versionConstraintOperator"),
                        "semver",
                    )?;
                    writer.write_bnode_literal(
                        &cb,
                        &format!("{PKG}versionConstraintValue"),
                        range,
                    )?;
                    triples += 4;
                }
                _ => {}
            }

            // What was not representable is recorded rather than guessed at.
            if let Some((issue_type, severity)) = spec.dq_issue() {
                triples += crate::forge::emit_dq_issue(
                    writer,
                    "collect-npm",
                    "dependency-spec",
                    &format!("{dep_key} -> {raw_spec}"),
                    issue_type,
                    severity,
                )?;
            }
        }
        Ok(triples)
    }
}

/// What a value in an npm dependency map actually says.
///
/// Every value was treated as a semver range and every key as a registry
/// package name. npm permits neither assumption (#41).
#[derive(Debug, PartialEq)]
enum NpmSpec<'a> {
    /// A semver range, dist-tag, or `*`. The map key names the package.
    Range(&'a str),
    /// `npm:<name>@<range>`: the map key is a local rename and `name` is the
    /// package that actually exists. This is how a package depends on two
    /// major versions of one library at once -- `string-width-cjs` and
    /// friends in the `cliui`/`wrap-ansi` chain.
    Alias { name: &'a str, range: &'a str },
    /// `file:`, `link:`, `workspace:`, `portal:` -- resolved from the
    /// checkout. The key still names the package; the value is not a version.
    Local(&'a str),
    /// `git+...`, `github:owner/repo`, a tarball URL -- says where to get the
    /// package, not which version of it.
    Source(&'a str),
    /// A scheme we do not know. Recorded, not guessed at.
    Unknown(&'a str),
}

impl<'a> NpmSpec<'a> {
    fn classify(spec: &'a str) -> Self {
        const LOCAL: [&str; 4] = ["file:", "link:", "workspace:", "portal:"];
        const SOURCE: [&str; 7] = [
            "git+",
            "git:",
            "github:",
            "gitlab:",
            "bitbucket:",
            "http:",
            "https:",
        ];

        if let Some(rest) = spec.strip_prefix("npm:") {
            // A scoped name starts with '@', so the separator is the LAST '@'
            // that is not the scope marker: npm:@scope/pkg@^1 -> @scope/pkg.
            return match rest.rfind('@') {
                Some(at) if at > 0 => NpmSpec::Alias {
                    name: &rest[..at],
                    range: &rest[at + 1..],
                },
                // npm:string-width, npm:@scope/pkg -- an alias with no range.
                _ => NpmSpec::Alias {
                    name: rest,
                    range: "",
                },
            };
        }
        if LOCAL.iter().any(|p| spec.starts_with(p)) {
            return NpmSpec::Local(spec);
        }
        if SOURCE.iter().any(|p| spec.starts_with(p)) || spec.ends_with(".tgz") {
            return NpmSpec::Source(spec);
        }
        // A semver range never contains a colon, so one we did not recognise
        // above is a scheme, not a version.
        if spec.contains(':') {
            return NpmSpec::Unknown(spec);
        }
        NpmSpec::Range(spec)
    }

    /// The registry package this depends on, when the map key is not it.
    fn registry_name(&self) -> Option<&'a str> {
        match self {
            NpmSpec::Alias { name, .. } if !name.is_empty() => Some(name),
            _ => None,
        }
    }

    /// The semver range, where the value really carries one.
    fn semver_range(&self) -> Option<&'a str> {
        match self {
            NpmSpec::Range(r) => Some(r),
            NpmSpec::Alias { range, .. } => Some(range),
            NpmSpec::Local(_) | NpmSpec::Source(_) | NpmSpec::Unknown(_) => None,
        }
    }

    /// `(issue_type, severity)` for a spec whose meaning the graph cannot
    /// carry, or `None` where nothing was lost.
    fn dq_issue(&self) -> Option<(&'static str, &'static str)> {
        match self {
            NpmSpec::Range(_) => None,
            // The local rename is real information the dependency edge no
            // longer carries, now that the edge points at the real package.
            NpmSpec::Alias { .. } => Some(("npm-aliased-dependency", "info")),
            NpmSpec::Local(_) => Some(("npm-local-dependency-spec", "info")),
            NpmSpec::Source(_) => Some(("npm-source-dependency-spec", "info")),
            NpmSpec::Unknown(_) => Some(("npm-unrecognized-dependency-spec", "warning")),
        }
    }
}

/// Read package names from a seed file (one per line).
pub fn read_seed_file(path: &str) -> Result<Vec<String>> {
    let file = File::open(path)?;
    let reader = BufReader::new(file);
    let mut names = Vec::new();

    for line_result in reader.lines() {
        let line = line_result?;
        let trimmed = line.trim();

        // Skip comments and blank lines
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }

        names.push(trimmed.to_string());
    }

    // Dedup
    names.sort();
    names.dedup();

    Ok(names)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http_transport::{HostLimiter, RetryPolicy};
    use std::io::{Read, Write};
    use std::time::Duration;
    use tempfile::NamedTempFile;

    #[test]
    fn test_read_seed_file() {
        let mut temp = NamedTempFile::new().unwrap();
        writeln!(temp, "# Comment line").unwrap();
        writeln!(temp, "express").unwrap();
        writeln!(temp, "").unwrap();
        writeln!(temp, "lodash").unwrap();
        writeln!(temp, "express").unwrap();
        temp.flush().unwrap();

        let names = read_seed_file(temp.path().to_str().unwrap()).unwrap();
        assert_eq!(names.len(), 2);
        assert_eq!(names[0], "express");
        assert_eq!(names[1], "lodash");
    }

    #[test]
    fn test_npm_package_deserialization() {
        let json = r#"{
            "name": "express",
            "description": "Fast web framework",
            "license": "MIT",
            "homepage": "https://expressjs.com",
            "dist-tags": {"latest": "4.19.2"},
            "versions": {
                "4.19.2": {
                    "dependencies": {"accepts": "~1.3.8", "body-parser": "1.20.2"},
                    "peerDependencies": {},
                    "dist": {"shasum": "abc123", "integrity": "sha512-xyz"}
                }
            }
        }"#;

        let pkg: NpmPackageDoc = serde_json::from_str(json).unwrap();
        assert_eq!(pkg.name, "express");
        assert_eq!(pkg.dist_tags.unwrap().get("latest").unwrap(), "4.19.2");
    }

    #[test]
    fn test_emit_npm_package_dual_typing() {
        let collector = NpmCollector::new("https://registry.npmjs.org".into());
        let temp_file = NamedTempFile::new().unwrap();
        let mut writer = NTriplesWriter::new(temp_file.reopen().unwrap());

        let mut versions = HashMap::new();
        let mut deps = HashMap::new();
        deps.insert("accepts".into(), "~1.3.8".into());

        versions.insert(
            "4.19.2".into(),
            NpmVersion {
                dependencies: Some(deps),
                dev_dependencies: None,
                peer_dependencies: None,
                optional_dependencies: None,
                dist: Some(NpmDist {
                    shasum: Some("abc123".into()),
                    integrity: Some("sha512-xyz".into()),
                }),
            },
        );

        let mut dist_tags = HashMap::new();
        dist_tags.insert("latest".into(), "4.19.2".into());

        let pkg = NpmPackageDoc {
            name: "express".into(),
            description: Some("Fast web framework".into()),
            license: Some("MIT".into()),
            homepage: Some("https://expressjs.com".into()),
            dist_tags: Some(dist_tags),
            versions: Some(versions),
        };

        let triples = collector.emit_package_triples(&mut writer, &pkg).unwrap();
        writer.flush().unwrap();

        let mut content = String::new();
        temp_file
            .reopen()
            .unwrap()
            .read_to_string(&mut content)
            .unwrap();

        assert!(content.contains("core#Package"));
        assert!(content.contains("npm#NpmPackage"));
        assert!(content.contains("\"express\""));
        assert!(content.contains("\"4.19.2\""));
        assert!(content.contains("directlyDependsOn"));
        assert!(content.contains("npm#integrity"));
        assert!(triples > 15);
    }

    // --- npm dependency specs are not all semver ranges (#41) ---

    /// Emit one package whose only dependency is `key: spec`, and return the
    /// N-Triples. Drives the real emitter, because the shape that hurts is
    /// what reaches the graph, not what a classifier returns.
    fn deps_output(key: &str, spec: &str) -> String {
        deps_output_of_kind(key, spec, "dependencies")
    }

    /// As above, but choosing which of package.json's dependency maps the
    /// entry goes in.
    fn deps_output_of_kind(key: &str, spec: &str, kind: &str) -> String {
        let collector = NpmCollector::new("https://registry.npmjs.org".into());
        let temp_file = NamedTempFile::new().unwrap();
        let mut writer = NTriplesWriter::new(temp_file.reopen().unwrap());

        let mut deps = HashMap::new();
        deps.insert(key.to_string(), spec.to_string());
        let mut version = NpmVersion {
            dependencies: None,
            dev_dependencies: None,
            peer_dependencies: None,
            optional_dependencies: None,
            dist: None,
        };
        match kind {
            "dependencies" => version.dependencies = Some(deps),
            "devDependencies" => version.dev_dependencies = Some(deps),
            "peerDependencies" => version.peer_dependencies = Some(deps),
            "optionalDependencies" => version.optional_dependencies = Some(deps),
            other => panic!("no such dependency map: {other}"),
        }
        let mut versions = HashMap::new();
        versions.insert("1.0.0".into(), version);
        let mut dist_tags = HashMap::new();
        dist_tags.insert("latest".into(), "1.0.0".into());

        let pkg = NpmPackageDoc {
            name: "cliui".into(),
            description: None,
            license: None,
            homepage: None,
            dist_tags: Some(dist_tags),
            versions: Some(versions),
        };
        collector.emit_package_triples(&mut writer, &pkg).unwrap();
        writer.flush().unwrap();

        let mut content = String::new();
        temp_file
            .reopen()
            .unwrap()
            .read_to_string(&mut content)
            .unwrap();
        content
    }

    fn identity(name: &str) -> String {
        package_identity_uri("npm", "registry", "any", name)
    }

    #[test]
    fn an_alias_depends_on_the_package_that_exists_not_on_the_local_rename() {
        // "string-width-cjs" was minted as a registry identity. Nothing will
        // ever collect it, so the edge pointed at a node with no describing
        // triples -- and the real dependency on string-width, along with any
        // CVE reachable through it, was never recorded at all.
        let out = deps_output("string-width-cjs", "npm:string-width@^4.2.0");
        assert!(
            out.contains(&format!(
                "directlyDependsOn> <{}>",
                identity("string-width")
            )),
            "{out}"
        );
        assert!(
            !out.contains(&identity("string-width-cjs")),
            "the local rename was minted as a registry package:\n{out}"
        );
        // The range still belongs to the constraint.
        assert!(out.contains("versionConstraintValue> \"^4.2.0\""), "{out}");
    }

    #[test]
    fn a_scoped_alias_keeps_its_scope() {
        // The scope marker is itself an '@', so splitting on the first one
        // would yield an empty name and a target of "@".
        let out = deps_output("pkg-cjs", "npm:@scope/pkg@^1.2.3");
        assert!(
            out.contains(&format!("directlyDependsOn> <{}>", identity("@scope/pkg"))),
            "{out}"
        );
        assert!(out.contains("versionConstraintValue> \"^1.2.3\""), "{out}");
    }

    #[test]
    fn an_alias_without_a_range_still_names_the_right_package() {
        let out = deps_output("sw", "npm:string-width");
        assert!(
            out.contains(&format!(
                "directlyDependsOn> <{}>",
                identity("string-width")
            )),
            "{out}"
        );
    }

    #[test]
    fn a_non_registry_spec_keeps_the_key_as_the_package() {
        // "lodash": "git+https://.../lodash" still depends on lodash; it only
        // says where to get it. Dropping the edge would lose a real one.
        for spec in [
            "file:../local",
            "link:../local",
            "workspace:*",
            "git+https://github.com/me/lodash.git",
            "github:me/lodash#branch",
            "https://example.invalid/lodash-1.0.0.tgz",
        ] {
            let out = deps_output("lodash", spec);
            assert!(
                out.contains(&format!("directlyDependsOn> <{}>", identity("lodash"))),
                "{spec} lost the dependency edge:\n{out}"
            );
            assert!(
                !out.contains("versionConstraintOperator"),
                "{spec} was labelled a version constraint:\n{out}"
            );
            assert!(
                !out.contains(&format!("versionConstraintValue> \"{spec}\"")),
                "{spec} was written as a constraint value:\n{out}"
            );
        }
    }

    #[test]
    fn a_plain_semver_range_is_unchanged() {
        // The common case, and the regression guard for everything above.
        let out = deps_output("accepts", "~1.3.8");
        assert!(out.contains(&format!("directlyDependsOn> <{}>", identity("accepts"))));
        assert!(
            out.contains("versionConstraintOperator> \"semver\""),
            "{out}"
        );
        assert!(out.contains("versionConstraintValue> \"~1.3.8\""), "{out}");
        assert!(
            !out.contains("dependency-spec"),
            "nothing was lost, so nothing should be reported:\n{out}"
        );
    }

    #[test]
    fn what_could_not_be_represented_is_recorded() {
        // A dropped constraint that leaves no trace is the same failure in a
        // quieter form.
        for (spec, issue) in [
            ("npm:string-width@^4.2.0", "npm-aliased-dependency"),
            ("file:../local", "npm-local-dependency-spec"),
            ("git+ssh://git@host/x.git", "npm-source-dependency-spec"),
            (
                "patch:lodash@^4#./p.patch",
                "npm-unrecognized-dependency-spec",
            ),
        ] {
            let out = deps_output("lodash", spec);
            assert!(
                out.contains(issue),
                "{spec} was not recorded as {issue}:\n{out}"
            );
            assert!(
                out.contains(spec),
                "the raw spec is what a reader needs:\n{out}"
            );
        }
    }

    #[test]
    fn dev_dependencies_reach_the_graph_as_build_time_edges() {
        // #45: the field was deserialized and silently dropped, so the npm
        // graph could not answer what was present at build time. They are
        // emitted as dev_depends, which dep_type_uri already routes to
        // buildDependsOn -- inflating reverse-dependency counts, but
        // accurately, and distinguishably from runtime edges.
        let out = deps_output_of_kind("eslint", "^9.0.0", "devDependencies");
        assert!(
            out.contains(&format!("directlyDependsOn> <{}>", identity("eslint"))),
            "{out}"
        );
        assert!(
            out.contains("dependencyType> <") && out.contains("buildDependsOn"),
            "a dev dependency must stay distinguishable from a runtime one:\n{out}"
        );
        assert!(out.contains("versionConstraintValue> \"^9.0.0\""), "{out}");
    }

    #[test]
    fn each_dependency_map_keeps_its_own_kind() {
        // Non-vacuous counterpart: if every map produced the same predicate,
        // the assertion above would say nothing.
        let runtime = deps_output_of_kind("accepts", "^1.0.0", "dependencies");
        let dev = deps_output_of_kind("accepts", "^1.0.0", "devDependencies");
        let optional = deps_output_of_kind("accepts", "^1.0.0", "optionalDependencies");
        assert!(runtime.contains("dependsOn>"), "{runtime}");
        assert!(!runtime.contains("buildDependsOn"), "{runtime}");
        assert!(dev.contains("buildDependsOn"), "{dev}");
        assert!(optional.contains("suggests"), "{optional}");
    }

    #[test]
    fn classification_covers_the_forms_npm_actually_permits() {
        use NpmSpec::*;
        assert_eq!(NpmSpec::classify("^1.2.3"), Range("^1.2.3"));
        assert_eq!(NpmSpec::classify("*"), Range("*"));
        assert_eq!(NpmSpec::classify("latest"), Range("latest"));
        assert_eq!(
            NpmSpec::classify("npm:string-width@^4.2.0"),
            Alias {
                name: "string-width",
                range: "^4.2.0"
            }
        );
        assert_eq!(
            NpmSpec::classify("npm:@scope/pkg@^1"),
            Alias {
                name: "@scope/pkg",
                range: "^1"
            }
        );
        assert_eq!(
            NpmSpec::classify("npm:@scope/pkg"),
            Alias {
                name: "@scope/pkg",
                range: ""
            }
        );
        assert_eq!(NpmSpec::classify("workspace:^"), Local("workspace:^"));
        assert_eq!(NpmSpec::classify("github:a/b"), Source("github:a/b"));
        assert_eq!(
            NpmSpec::classify("https://h/x.tgz"),
            Source("https://h/x.tgz")
        );
        // A semver range never contains a colon, so one that does is a
        // scheme we have not taught this function about.
        assert_eq!(NpmSpec::classify("patch:x@^1"), Unknown("patch:x@^1"));
    }

    // ── Characterization: what an uncached fetch_package does ───────────
    // These pin the behaviour carried over from the shared-transport
    // migration. No transport-error test: those retries sleep
    // 1+2+4+8 = 15 seconds.

    #[test]
    fn characterize_fetch_returns_doc_on_200() {
        let mut server = mockito::Server::new();
        let mock = server
            .mock("GET", "/left-pad")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(r#"{"name":"left-pad","versions":{}}"#)
            .expect(1)
            .create();

        let collector = NpmCollector::new(server.url());
        let doc = collector
            .fetch_package("left-pad", &None)
            .result
            .expect("200 should yield a package doc");

        mock.assert();
        assert_eq!(doc.name, "left-pad");
    }

    #[test]
    fn characterize_fetch_404_is_not_found_without_retry() {
        let mut server = mockito::Server::new();
        let mock = server
            .mock("GET", "/definitely-missing")
            .with_status(404)
            .expect(1) // exactly one request: 404 is terminal today
            .create();

        let collector = NpmCollector::new(server.url());
        let err = collector
            .fetch_package("definitely-missing", &None)
            .result
            .expect_err("404 should be an error");

        mock.assert();
        assert!(
            matches!(err, FetchError::NotFound { .. }),
            "404 should be NotFound, got: {err}"
        );
    }

    #[test]
    fn characterize_429_with_retry_after_is_retried_then_succeeds() {
        let mut server = mockito::Server::new();
        let rate_limited = server
            .mock("GET", "/slowpkg")
            .with_status(429)
            .with_header("retry-after", "1")
            .expect(1)
            .create();
        let ok = server
            .mock("GET", "/slowpkg")
            .with_status(200)
            .with_body(r#"{"name":"slowpkg"}"#)
            .expect(1)
            .create();

        let collector = NpmCollector::new(server.url());
        let doc = collector
            .fetch_package("slowpkg", &None)
            .result
            .expect("should succeed after the rate limit clears");

        rate_limited.assert();
        ok.assert();
        assert_eq!(doc.name, "slowpkg");
    }

    #[test]
    fn migrated_500_is_retried_then_reported_as_an_http_error() {
        // Deliberate change from the pre-migration behaviour: npm used to
        // hand a 500 body to serde_json after a single request, because it
        // checked only for 429 and 404. is_retryable() now treats 5xx as
        // transient.
        let mut server = mockito::Server::new();
        let mock = server
            .mock("GET", "/brokenpkg")
            .with_status(500)
            .with_body("upstream exploded")
            .expect(3)
            .create();

        let collector = NpmCollector::new(server.url()).with_transport(
            HttpTransport::new()
                .with_policy(RetryPolicy {
                    max_attempts: 3,
                    base_delay: Duration::from_millis(1),
                    max_delay: Duration::from_millis(4),
                    jitter: false,
                })
                .with_limiter(HostLimiter::new(Duration::from_millis(0))),
        );
        let err = collector
            .fetch_package("brokenpkg", &None)
            .result
            .expect_err("500 should still be an error after retries");

        mock.assert();
        assert!(
            err.to_string().contains("500"),
            "error should name the status, got: {err}"
        );
    }

    #[test]
    fn characterize_malformed_json_body_is_a_parse_error() {
        let mut server = mockito::Server::new();
        let mock = server
            .mock("GET", "/badjson")
            .with_status(200)
            .with_body("{not json")
            .expect(1)
            .create();

        let collector = NpmCollector::new(server.url());
        let err = collector
            .fetch_package("badjson", &None)
            .result
            .expect_err("malformed JSON should fail");

        mock.assert();
        assert!(
            matches!(err, FetchError::Parse { .. }),
            "parse failure must be reported as a parse error, got: {err}"
        );
    }

    // ── Parallel spidering and caching ──────────────────────────────────

    /// A transport that neither paces nor waits between retries.
    fn fast_transport() -> HttpTransport {
        HttpTransport::new()
            .with_policy(RetryPolicy {
                max_attempts: 2,
                base_delay: Duration::from_millis(1),
                max_delay: Duration::from_millis(2),
                jitter: false,
            })
            .with_limiter(HostLimiter::new(Duration::from_millis(0)))
    }

    /// A package document whose latest version (1.0.0) has the given maps.
    fn doc_json(name: &str, deps: &str, optional: &str, peer: &str, dev: &str) -> String {
        format!(
            r#"{{"name":"{name}","dist-tags":{{"latest":"1.0.0"}},"versions":{{"1.0.0":{{"dependencies":{{{deps}}},"optionalDependencies":{{{optional}}},"peerDependencies":{{{peer}}},"devDependencies":{{{dev}}}}}}}}}"#
        )
    }

    fn mock_doc(server: &mut mockito::Server, name: &str, body: String) -> mockito::Mock {
        server
            .mock("GET", format!("/{name}").as_str())
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(body)
            .create()
    }

    fn seed_file(names: &[&str]) -> NamedTempFile {
        let mut f = NamedTempFile::new().unwrap();
        for n in names {
            writeln!(f, "{n}").unwrap();
        }
        f.flush().unwrap();
        f
    }

    fn collect_from(
        collector: &NpmCollector,
        seeds: &[&str],
        max_depth: u32,
        max_packages: usize,
    ) -> (usize, String) {
        let seed = seed_file(seeds);
        let out = NamedTempFile::new().unwrap();
        let (packages, _) = collector
            .collect(
                seed.path().to_str().unwrap(),
                max_depth,
                max_packages,
                out.path().to_str().unwrap(),
            )
            .unwrap();
        (packages, std::fs::read_to_string(out.path()).unwrap())
    }

    #[test]
    fn spidering_follows_runtime_and_optional_dependencies_only() {
        let doc: NpmPackageDoc = serde_json::from_str(&doc_json(
            "app",
            r#""runtime":"^1","renamed":"npm:@scope/real@^2","from-git":"github:o/r","local":"file:../x""#,
            r#""opt":"~3""#,
            r#""peer":"*""#,
            r#""dev":"^4""#,
        ))
        .unwrap();
        assert_eq!(
            doc.spider_targets(),
            vec!["@scope/real".to_string(), "opt".into(), "runtime".into()]
        );
    }

    #[test]
    fn collect_walks_the_dependency_graph_in_parallel() {
        let mut server = mockito::Server::new();
        let mocks = [
            mock_doc(&mut server, "a", doc_json("a", r#""b":"^1""#, r#""c":"^1""#, "", r#""devonly":"^1""#)),
            mock_doc(&mut server, "b", doc_json("b", r#""d":"^1""#, "", "", "")),
            mock_doc(&mut server, "c", doc_json("c", r#""b":"^1""#, "", "", "")),
            mock_doc(&mut server, "d", doc_json("d", "", "", "", "")),
        ];
        let never = server.mock("GET", "/devonly").expect(0).create();

        let collector = NpmCollector::new(server.url())
            .with_transport(fast_transport())
            .with_threads(4);
        let (packages, out) = collect_from(&collector, &["a"], 5, 100);

        assert_eq!(packages, 4);
        for m in &mocks {
            m.assert(); // each package fetched exactly once
        }
        never.assert();
        for name in ["a", "b", "c", "d"] {
            assert!(out.contains(&format!("\"{name}\"")), "missing {name}");
        }
    }

    #[test]
    fn max_depth_zero_collects_the_seeds_only() {
        let mut server = mockito::Server::new();
        let a = mock_doc(&mut server, "a", doc_json("a", r#""b":"^1""#, "", "", ""));
        let b = server.mock("GET", "/b").expect(0).create();

        let collector = NpmCollector::new(server.url()).with_transport(fast_transport());
        let (packages, _) = collect_from(&collector, &["a"], 0, 100);

        assert_eq!(packages, 1);
        a.assert();
        b.assert();
    }

    #[test]
    fn max_packages_stops_the_spider() {
        let mut server = mockito::Server::new();
        mock_doc(&mut server, "a", doc_json("a", r#""b":"^1","c":"^1""#, "", "", ""));
        mock_doc(&mut server, "b", doc_json("b", "", "", "", ""));
        mock_doc(&mut server, "c", doc_json("c", "", "", "", ""));

        let collector = NpmCollector::new(server.url())
            .with_transport(fast_transport())
            .with_threads(1);
        let (packages, _) = collect_from(&collector, &["a"], 5, 2);

        assert_eq!(packages, 2);
    }

    #[test]
    fn a_second_run_inside_the_ttl_is_served_from_cache() {
        let mut server = mockito::Server::new();
        let a = server
            .mock("GET", "/a")
            .with_status(200)
            .with_header("etag", "\"a1\"")
            .with_body(doc_json("a", "", "", "", ""))
            .expect(1)
            .create();
        let tmp = tempfile::TempDir::new().unwrap();

        for _ in 0..2 {
            let collector = NpmCollector::new(server.url())
                .with_transport(fast_transport())
                .with_cache(tmp.path().to_str().unwrap())
                .unwrap();
            let (packages, _) = collect_from(&collector, &["a"], 0, 100);
            assert_eq!(packages, 1);
        }
        a.assert();
    }

    #[test]
    fn an_expired_entry_is_revalidated_with_its_etag() {
        use crate::http_cache::MockClock;
        use std::sync::Arc;

        let mut server = mockito::Server::new();
        let tmp = tempfile::TempDir::new().unwrap();
        let cache_dir = tmp.path().to_str().unwrap();
        let url = format!("{}/etag-pkg", server.url());
        let clock = Arc::new(MockClock::new(1_000_000));

        let cache = HttpCache::with_clock(cache_dir, "npm", clock.clone()).unwrap();
        cache
            .put(
                &url,
                doc_json("etag-pkg", "", "", "", "").as_bytes(),
                Some("\"v1\""),
                200,
                Some(Duration::from_secs(60)),
            )
            .unwrap();
        clock.advance(120);

        let mock = server
            .mock("GET", "/etag-pkg")
            .match_header("If-None-Match", "\"v1\"")
            .with_status(304)
            .expect(1)
            .create();

        let collector = NpmCollector::new(server.url()).with_transport(fast_transport());
        let fetcher = Some(CachedFetcher::new(cache, Duration::from_secs(3600), false));
        let outcome = collector.fetch_package("etag-pkg", &fetcher);

        mock.assert();
        assert!(outcome.was_network_hit, "a 304 is a network hit");
        assert_eq!(outcome.result.expect("304 serves the cached body").name, "etag-pkg");
    }

    #[test]
    fn the_registry_is_not_paced() {
        assert_eq!(
            crate::http_transport::HostLimiter::default().interval_for("registry.npmjs.org"),
            Duration::ZERO
        );
    }

    #[test]
    fn legacy_shapes_from_old_publishes_do_not_lose_the_package() {
        let doc: NpmPackageDoc = serde_json::from_str(
            r#"{"name":"old","description":["x"],"license":{"type":"MIT","url":"u"},
                "dist-tags":{"latest":"1.0.0"},
                "versions":{"0.1.0":{"devDependencies":{"vows":{"version":"0.6.4"}},"dependencies":["a"]},
                            "1.0.0":{"dependencies":{"a":"^1","b":{"version":"2"}}}}}"#,
        )
        .expect("legacy shapes should parse");
        assert_eq!(doc.license.as_deref(), Some("MIT"));
        assert_eq!(doc.description, None);
        assert_eq!(doc.spider_targets(), vec!["a".to_string()]);
    }
}

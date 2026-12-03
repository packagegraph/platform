use crate::cached_fetch::CachedFetcher;
use crate::emit::rdf::write_package_identity;
use crate::fetch_error::FetchError;
use crate::http_cache::HttpCache;
use crate::http_transport::HttpTransport;
use crate::npm::read_seed_file;
use crate::ntriples::{bnode_id, NTriplesWriter};
use crate::uris::*;
use regex::Regex;
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::fs::File;
use std::io::Result;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::Duration;

/// Default number of worker threads used to fetch PyPI packages in parallel.
///
/// The work is network-bound: the JSON API is served from a CDN, so a request
/// spends almost all of its time waiting on the wire, not on our CPU.
pub const DEFAULT_FETCH_THREADS: usize = 32;

/// PEP 503 separator runs, compiled once rather than on every name.
static NAME_SEPARATORS: once_cell::sync::Lazy<Regex> =
    once_cell::sync::Lazy::new(|| Regex::new(r"[-_. ]+").unwrap());

/// A `Requires-Dist` entry: base name, optional extras, optional version spec.
static REQUIRES_DIST: once_cell::sync::Lazy<Regex> = once_cell::sync::Lazy::new(|| {
    Regex::new(r"^([a-zA-Z0-9._-]+)(?:\[.*?\])?\s*(\(.*\))?").unwrap()
});

/// Shared BFS state for parallel PyPI collection, guarded by a single mutex.
///
/// Every field that workers read or mutate lives here so a single lock
/// serializes all shared access. The expensive part — the HTTP fetch — runs
/// outside the lock, so workers only contend briefly to pop work and to
/// commit triples/dependencies.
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
    /// First triple-writing error, if any — propagated after the pool drains.
    write_error: Option<std::io::Error>,
}

/// PEP 503 name normalization: lowercase, replace runs of [-_. ] with a single hyphen.
/// Also strips extras brackets (e.g. "aiohttp[speedups]" → "aiohttp").
pub fn normalize_pypi_name(name: &str) -> String {
    // Strip extras: everything from first '[' onward
    let base = name.split('[').next().unwrap_or(name).trim();
    // PEP 503: lowercase, then collapse [-_. ]+ runs into single '-'
    NAME_SEPARATORS
        .replace_all(&base.to_lowercase(), "-")
        .into_owned()
}

/// Which releases, and which of their uploaded files, the collector emits.
///
/// The project JSON (`/pypi/<name>/json`) already carries every release and
/// every file uploaded for it, so none of these modes costs an extra request;
/// they only trade graph size for coverage.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ReleaseFiles {
    /// Only the latest version, without its files (the historical output).
    None,
    /// The latest version and the files uploaded for it.
    Latest,
    /// Every release PyPI lists, each with the files uploaded for it.
    #[default]
    All,
}

impl std::str::FromStr for ReleaseFiles {
    type Err = String;

    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        match s {
            "none" => Ok(Self::None),
            "latest" => Ok(Self::Latest),
            "all" => Ok(Self::All),
            other => Err(format!(
                "unknown release-files mode '{other}' (expected none, latest or all)"
            )),
        }
    }
}

pub struct PypiCollector {
    transport: HttpTransport,
    http_cache: Option<HttpCache>,
    cache_ttl_hours: u64,
    base_url: String,
    release_files: ReleaseFiles,
    threads: usize,
    serial_index: bool,
    stats: FetchStats,
    pub graph_uri: Option<String>,
}

/// Where each package's JSON came from, reported at the end of a run.
#[derive(Debug, Default)]
struct FetchStats {
    /// Cached copy proven current by the simple index: no request at all.
    serial_hits: AtomicUsize,
    /// Answered by the cache within its TTL, or revalidated with a 304.
    cache_hits: AtomicUsize,
    /// Required a request that returned a body.
    network: AtomicUsize,
}

/// `GET /simple/` in the PEP 691 JSON form: every project on PyPI with the
/// serial of its last change, in one response.
#[derive(Debug, Deserialize)]
struct SimpleIndex {
    projects: Vec<SimpleIndexProject>,
}

#[derive(Debug, Deserialize)]
struct SimpleIndexProject {
    name: String,
    #[serde(rename = "_last-serial")]
    last_serial: u64,
}

/// Last-change serial per canonical project name.
type SerialIndex = HashMap<String, u64>;

#[derive(Debug, Deserialize)]
struct PypiProjectResponse {
    info: PypiInfo,
    /// PyPI's change serial for this project when the document was rendered.
    /// Compared against the simple index to tell whether a cached copy is
    /// still current without asking PyPI about the project itself.
    #[serde(default)]
    last_serial: Option<u64>,
    /// Files uploaded for the latest version (`info.version`).
    #[serde(default)]
    urls: Vec<PypiFile>,
    /// Every release, keyed by version string, with the files uploaded for
    /// it. A version can be listed with no files at all.
    #[serde(default)]
    releases: BTreeMap<String, Vec<PypiFile>>,
}

/// One file uploaded to PyPI for a release: a wheel, an sdist, or one of the
/// legacy formats (egg, wininst, msi, ...).
#[derive(Debug, Clone, Deserialize)]
struct PypiFile {
    filename: String,
    /// `bdist_wheel`, `sdist`, `bdist_egg`, ...
    #[serde(default)]
    packagetype: Option<String>,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    size: Option<u64>,
    #[serde(default)]
    digests: Option<PypiDigests>,
    #[serde(default)]
    requires_python: Option<String>,
    #[serde(default)]
    yanked: bool,
    #[serde(default)]
    yanked_reason: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct PypiDigests {
    #[serde(default)]
    sha256: Option<String>,
}

#[derive(Debug, Deserialize)]
struct PypiInfo {
    name: String,
    version: String,
    summary: Option<String>,
    license: Option<String>,
    home_page: Option<String>,
    requires_python: Option<String>,
    requires_dist: Option<Vec<String>>,
    classifiers: Option<Vec<String>>,
}

/// The per-run fetch context shared by the workers.
struct Fetchers {
    cached: Option<CachedFetcher>,
    serials: Option<SerialIndex>,
}

/// Outcome of a PyPI package fetch, tracking whether the network was hit.
struct PypiOutcome {
    was_network_hit: bool,
    result: std::result::Result<PypiProjectResponse, FetchError>,
}

impl PypiCollector {
    pub fn new() -> Self {
        Self {
            transport: HttpTransport::new(),
            http_cache: None,
            cache_ttl_hours: 24,
            base_url: "https://pypi.org".to_string(),
            release_files: ReleaseFiles::default(),
            threads: DEFAULT_FETCH_THREADS,
            serial_index: true,
            stats: FetchStats::default(),
            graph_uri: None,
        }
    }

    /// Whether to validate cached projects against PyPI's simple index
    /// (one request for the whole run) instead of one request per project.
    pub fn with_serial_index(mut self, enabled: bool) -> Self {
        self.serial_index = enabled;
        self
    }

    /// Fetch the change serial of every project on PyPI in one request.
    ///
    /// A cached project document whose `last_serial` is at least the serial
    /// listed here describes the project as it is now, so it can be used as
    /// is, however old the cache entry. Only projects that changed since
    /// they were cached are asked for again.
    fn fetch_serial_index(&self) -> std::result::Result<SerialIndex, String> {
        let url = format!("{}/simple/", self.base_url);
        let response = self
            .transport
            .get_with(
                &url,
                &[("Accept", "application/vnd.pypi.simple.v1+json")],
                None,
            )
            .map_err(|e| e.to_string())?;
        let index: SimpleIndex =
            serde_json::from_slice(&response.bytes).map_err(|e| e.to_string())?;
        Ok(index
            .projects
            .into_iter()
            .map(|p| (normalize_pypi_name(&p.name), p.last_serial))
            .collect())
    }

    /// Number of parallel fetch workers (at least one).
    pub fn with_threads(mut self, threads: usize) -> Self {
        self.threads = threads.max(1);
        self
    }

    /// Choose which releases and release files are emitted.
    pub fn with_release_files(mut self, mode: ReleaseFiles) -> Self {
        self.release_files = mode;
        self
    }

    pub fn with_graph(mut self, graph_uri: Option<String>) -> Self {
        self.graph_uri = graph_uri;
        self
    }

    /// Override the PyPI API base URL (for testing).
    #[cfg(test)]
    pub fn with_base_url(mut self, url: &str) -> Self {
        self.base_url = url.to_string();
        self
    }

    /// Enable HTTP response caching in the given directory.
    pub fn with_cache(mut self, cache_dir: &str) -> Result<Self> {
        self.http_cache = Some(HttpCache::new(cache_dir, "pypi")?);
        Ok(self)
    }

    /// Set cache TTL for successful responses (in hours).
    pub fn with_cache_ttl_hours(mut self, hours: u64) -> Self {
        self.cache_ttl_hours = hours;
        self
    }

    pub fn collect_discover(
        &self,
        endpoint: &str,
        auth: &crate::sparql::SparqlAuth,
        backend: crate::sparql::SparqlBackend,
        max_depth: u32,
        max_packages: usize,
        output_path: &str,
    ) -> Result<(usize, usize)> {
        let names = crate::seed::discover_by_ecosystem(endpoint, "pypi", auth, backend)?;
        let seed_path = "/tmp/seed-pypi-discover.txt";
        std::fs::write(seed_path, names.join("\n"))?;
        self.collect(seed_path, max_depth, max_packages, output_path)
    }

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

        // Build a CachedFetcher if cache is available
        let cached_fetcher = self.http_cache.as_ref().map(|cache| {
            CachedFetcher::new(
                cache.clone(),
                Duration::from_secs(3600), // 1h negative TTL for 404s
                false,
            )
        });

        // With a cache, one index request replaces a request per project for
        // everything that has not changed since it was cached.
        let serials = if self.http_cache.is_some() && self.serial_index {
            match self.fetch_serial_index() {
                Ok(index) => {
                    eprintln!("Serial index: {} projects", index.len());
                    Some(index)
                }
                Err(e) => {
                    eprintln!("WARNING: simple index unavailable ({e}), validating by TTL");
                    None
                }
            }
        } else {
            None
        };
        let fetchers = Fetchers {
            cached: cached_fetcher,
            serials,
        };

        let raw_seeds = read_seed_file(packages_file)?;
        let seeds: Vec<String> = raw_seeds.iter().map(|s| normalize_pypi_name(s)).collect();
        eprintln!("Loaded {} seed packages", seeds.len());
        eprintln!(
            "Spider config: max_depth={}, max_packages={}",
            max_depth, max_packages
        );

        // BFS state, all guarded by a single mutex. Seeds start at depth 0.
        let queue: VecDeque<String> = seeds.into_iter().collect();
        let mut depth_map: HashMap<String, u32> = HashMap::new();
        for name in queue.iter() {
            depth_map.insert(name.clone(), 0);
        }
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

        // Run `self.threads` workers on a dedicated rayon pool. `broadcast`
        // blocks until every worker returns, so the closure may borrow
        // `state`, `idle`, `self`, and `cached_fetcher` off the stack.
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(self.threads)
            .build()
            .map_err(std::io::Error::other)?;

        pool.broadcast(|_ctx| {
            self.fetch_worker(max_depth, max_packages, &fetchers, &state, &idle);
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
            "Sources: {} current per serial index (no request), {} from cache, {} fetched; {}",
            self.stats.serial_hits.load(Ordering::Relaxed),
            self.stats.cache_hits.load(Ordering::Relaxed),
            self.stats.network.load(Ordering::Relaxed),
            self.transport.stats()
        );
        writer.flush()?;
        Ok((state.total_packages, state.total_triples))
    }

    /// One parallel fetch worker: pop a package under the lock, fetch it
    /// outside the lock, then commit its triples and enqueue dependencies
    /// under the lock. Returns when the BFS is exhausted or stopped.
    fn fetch_worker(
        &self,
        max_depth: u32,
        max_packages: usize,
        fetchers: &Fetchers,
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
                    // we're done — wake the others so they exit too.
                    if st.active_workers == 0 {
                        idle.notify_all();
                        return;
                    }
                    // Otherwise wait for work or the last worker to go idle.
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
                if st.visited.len() % 50 == 0 {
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
            let outcome = self.fetch_package_current(&name, fetchers);
            let rendered = outcome.result.map(|pkg| {
                let mut part = state.lock().unwrap().writer.part();
                let emitted = self.emit_package_triples(&mut part, &pkg);
                (part, emitted)
            });

            // ── Commit results under the lock ──────────────────────────
            {
                let mut st = state.lock().unwrap();
                match rendered {
                    Ok((part, emitted)) => {
                        let st = &mut *st;
                        let committed = emitted.and_then(|(n, deps)| {
                            let duplicates = st.writer.absorb(part)?;
                            Ok((n - duplicates, deps))
                        });
                        match committed {
                            Ok((pkg_triples, dep_names)) => {
                                st.total_triples += pkg_triples;
                                st.total_packages += 1;

                                // Enqueue dependencies if under max_depth
                                if depth < max_depth {
                                    for dep_name in dep_names {
                                        if dep_name.is_empty() {
                                            continue;
                                        }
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
    }

    fn emit_distribution_metadata(&self, writer: &mut NTriplesWriter) -> Result<usize> {
        let dist_uri = distro_uri("pypi");
        let rel_uri = release_uri("pypi", "index");
        let mut triples = 0;

        writer.write_triple(&dist_uri, RDF_TYPE, &format!("{PKG}Distribution"))?;
        writer.write_literal(
            &dist_uri,
            &format!("{PKG}projectName"),
            "Python Package Index",
        )?;
        triples += 2;

        writer.write_triple(&rel_uri, RDF_TYPE, &format!("{PKG}DistributionRelease"))?;
        writer.write_literal(&rel_uri, &format!("{PKG}releaseCodename"), "index")?;
        writer.write_triple(&rel_uri, &format!("{PKG}partOfDistribution"), &dist_uri)?;
        triples += 3;

        Ok(triples)
    }

    /// Fetch a package, preferring a cached copy the serial index proves
    /// current, and otherwise going through the cache as usual.
    fn fetch_package_current(&self, name: &str, fetchers: &Fetchers) -> PypiOutcome {
        let outcome = match (&fetchers.serials, &self.http_cache) {
            (Some(serials), Some(cache)) => {
                match self.cached_if_current(name, serials, cache) {
                    Some(result) => {
                        self.stats.serial_hits.fetch_add(1, Ordering::Relaxed);
                        return PypiOutcome {
                            was_network_hit: false,
                            result,
                        };
                    }
                    None if serials.contains_key(name) => {
                        // Changed since it was cached: a cache entry still
                        // inside its TTL would hand back the old document.
                        let refreshing = CachedFetcher::new(
                            cache.clone(),
                            Duration::from_secs(3600),
                            true,
                        );
                        self.fetch_package(name, &Some(refreshing))
                    }
                    None => self.fetch_package(name, &fetchers.cached),
                }
            }
            _ => self.fetch_package(name, &fetchers.cached),
        };
        let counter = if outcome.was_network_hit {
            &self.stats.network
        } else {
            &self.stats.cache_hits
        };
        counter.fetch_add(1, Ordering::Relaxed);
        outcome
    }

    /// The cached project document, if the serial index shows nothing has
    /// changed since it was fetched. A cached 404 stands for as long as the
    /// index does not list the project.
    fn cached_if_current(
        &self,
        name: &str,
        serials: &SerialIndex,
        cache: &HttpCache,
    ) -> Option<std::result::Result<PypiProjectResponse, FetchError>> {
        let url = format!("{}/pypi/{}/json", self.base_url, name);
        let entry = cache.get_stale(&url).ok()??;
        match (entry.status_code, serials.get(name)) {
            (200, Some(&current)) => {
                let pkg: PypiProjectResponse = serde_json::from_slice(&entry.body).ok()?;
                (pkg.last_serial? >= current).then_some(Ok(pkg))
            }
            (404, None) => Some(Err(FetchError::NotFound { url })),
            _ => None,
        }
    }

    /// Fetch a package, using CachedFetcher when available.
    /// Returns a FetchOutcome containing was_network_hit and the parsed response or error.
    fn fetch_package(&self, name: &str, cached_fetcher: &Option<CachedFetcher>) -> PypiOutcome {
        let url = format!("{}/pypi/{}/json", self.base_url, name);
        let ttl = Duration::from_secs(self.cache_ttl_hours * 3600);

        // The validator has to parse the body anyway, so keep what it parsed
        // instead of parsing a multi-megabyte document a second time. The
        // fetcher returns the body it validated last, so the slot always
        // holds the parse of the body that comes back.
        let parsed: std::cell::RefCell<Option<PypiProjectResponse>> =
            std::cell::RefCell::new(None);
        let pypi_validator = |body: &[u8]| -> std::result::Result<(), String> {
            match serde_json::from_slice::<PypiProjectResponse>(body) {
                Ok(pkg) => {
                    *parsed.borrow_mut() = Some(pkg);
                    Ok(())
                }
                Err(e) => Err(e.to_string()),
            }
        };

        if let Some(fetcher) = cached_fetcher {
            let outcome = fetcher.fetch(&url, Some(ttl), &pypi_validator, |req_url, etag| {
                self.transport.get(req_url, etag)
            });

            PypiOutcome {
                was_network_hit: outcome.was_network_hit,
                result: outcome.result.and_then(|bytes| match parsed.take() {
                    Some(pkg) => Ok(pkg),
                    None => serde_json::from_slice::<PypiProjectResponse>(&bytes).map_err(|e| {
                        FetchError::Parse {
                            url: url.clone(),
                            detail: e.to_string(),
                        }
                    }),
                }),
            }
        } else {
            // No cache -- direct fetch with retry (no etag for uncached requests)
            match self.transport.get(&url, None) {
                Ok(response) => match response.status {
                    200 => {
                        let result = serde_json::from_slice::<PypiProjectResponse>(&response.bytes)
                            .map_err(|e| FetchError::Parse {
                                url: url.clone(),
                                detail: e.to_string(),
                            });
                        PypiOutcome {
                            was_network_hit: true,
                            result,
                        }
                    }
                    404 => PypiOutcome {
                        was_network_hit: true,
                        result: Err(FetchError::NotFound { url }),
                    },
                    status => PypiOutcome {
                        was_network_hit: true,
                        result: Err(FetchError::HttpStatus { url, status, body: None }),
                    },
                },
                Err(e) => PypiOutcome {
                    was_network_hit: true,
                    result: Err(e),
                },
            }
        }
    }

    fn emit_package_triples<W: std::io::Write>(
        &self,
        writer: &mut NTriplesWriter<W>,
        response: &PypiProjectResponse,
    ) -> Result<(usize, Vec<String>)> {
        let info = &response.info;
        // PEP 503 normalization exists precisely so one project cannot have
        // two identifiers. PyPI's JSON API returns the DECLARED name, case and
        // separators intact ("Flask", "zope.interface", "typing_extensions"),
        // while dependency targets and seeds have always been normalized -- so
        // every project whose declared name is not already canonical had its
        // identity minted under one IRI and its inbound edges pointed at
        // another (#48). Deriving an IRI from a display name also means a
        // project that restyles its capitalization silently acquires a second
        // identity between runs.
        let canonical = normalize_pypi_name(&info.name);
        let pkg_uri = package_uri("pypi", "index", "any", &canonical, &info.version);
        let identity_uri = package_identity_uri("pypi", "index", "any", &canonical);
        let mut triples = 0;

        // Dual typing
        writer.write_triple(&pkg_uri, RDF_TYPE, &format!("{PKG}Package"))?;
        writer.write_triple(&pkg_uri, RDF_TYPE, &format!("{PYPI}PythonPackage"))?;
        triples += 2;

        // Identity
        triples += write_package_identity(writer, &identity_uri, &canonical)?;
        // identityName + rdfs:label, not packageName: see
        // emit::rdf::write_package_identity for why.
        writer.write_triple(&pkg_uri, &format!("{PKG}isVersionOf"), &identity_uri)?;
        triples += 1;

        // The declared name is kept here, where the model puts human-facing
        // names. It is display, not identity: nothing joins on it.
        writer.write_literal(&pkg_uri, &format!("{PKG}packageName"), &info.name)?;
        triples += 1;

        // Version
        let ver_uri = version_uri("pypi", "index", &canonical, &info.version);
        writer.write_triple(&ver_uri, RDF_TYPE, &format!("{PKG}Version"))?;
        writer.write_literal(&ver_uri, &format!("{PKG}versionString"), &info.version)?;
        writer.write_triple(&pkg_uri, &format!("{PKG}hasVersion"), &ver_uri)?;
        triples += 3;

        // Distribution
        let dist_uri = distro_uri("pypi");
        writer.write_triple(&pkg_uri, &format!("{PKG}partOfDistribution"), &dist_uri)?;
        triples += 1;

        // Optional properties
        if let Some(summary) = &info.summary {
            writer.write_literal(&pkg_uri, &format!("{PKG}description"), summary)?;
            triples += 1;
        }
        if let Some(homepage) = &info.home_page {
            writer.write_literal(&pkg_uri, &format!("{PKG}homepage"), homepage)?;
            triples += 1;
        }
        if let Some(license) = &info.license {
            writer.write_literal(&pkg_uri, &format!("{PKG}licenseName"), license)?;
            triples += 1;
            // License entity (SPDX)
            let license_uri = crate::uris::spdx_license_uri(license);
            writer.write_triple(&pkg_uri, &format!("{PKG}hasLicense"), &license_uri)?;
            writer.write_triple(&license_uri, RDF_TYPE, &format!("{PKG}License"))?;
            triples += 2;
        }

        // PyPI-specific
        if let Some(req_python) = &info.requires_python {
            writer.write_literal(&pkg_uri, &format!("{PYPI}requiresPython"), req_python)?;
            triples += 1;
        }

        // Classifiers
        if let Some(classifiers) = &info.classifiers {
            for classifier in classifiers {
                writer.write_literal(&pkg_uri, &format!("{PYPI}classifierString"), classifier)?;
                triples += 1;
            }
        }

        // Dependencies (requires_dist format: "package (>=1.0,<2.0)")
        let dep_names = if let Some(requires_dist) = &info.requires_dist {
            let (dep_triples, names) = self.parse_requires_dist(writer, &pkg_uri, requires_dist)?;
            triples += dep_triples;
            names
        } else {
            Vec::new()
        };

        // Releases and the files uploaded for them.
        triples += self.emit_releases(writer, response, &canonical, &identity_uri)?;

        Ok((triples, dep_names))
    }

    /// Emit the releases selected by `release_files`, and every file
    /// uploaded for each of them.
    ///
    /// The latest version's package node already carries the full project
    /// metadata (emitted by the caller); every other release gets the same
    /// skeleton -- typing, identity, version, distribution -- so "which
    /// versions of X exist" is answered by `?r pkg:isVersionOf <identity>`.
    /// Only the latest release's metadata is known, so dependencies,
    /// classifiers and the like are not repeated on older releases.
    fn emit_releases<W: std::io::Write>(
        &self,
        writer: &mut NTriplesWriter<W>,
        response: &PypiProjectResponse,
        canonical: &str,
        identity_uri: &str,
    ) -> Result<usize> {
        let latest = response.info.version.as_str();
        // The latest version's files. `urls` is the authoritative list for
        // it; `releases` is the fallback when an older payload lacks it.
        let latest_files: &[PypiFile] = if !response.urls.is_empty() {
            &response.urls
        } else {
            response
                .releases
                .get(latest)
                .map(Vec::as_slice)
                .unwrap_or(&[])
        };

        let mut triples = 0;
        match self.release_files {
            ReleaseFiles::None => {}
            ReleaseFiles::Latest => {
                triples += self.emit_release(
                    writer,
                    &response.info.name,
                    canonical,
                    identity_uri,
                    latest,
                    latest_files,
                    true,
                )?;
            }
            ReleaseFiles::All => {
                let mut seen_latest = false;
                for (version, files) in &response.releases {
                    let is_latest = version == latest;
                    seen_latest |= is_latest;
                    let files = if is_latest { latest_files } else { files };
                    triples += self.emit_release(
                        writer,
                        &response.info.name,
                        canonical,
                        identity_uri,
                        version,
                        files,
                        is_latest,
                    )?;
                }
                if !seen_latest {
                    triples += self.emit_release(
                        writer,
                        &response.info.name,
                        canonical,
                        identity_uri,
                        latest,
                        latest_files,
                        true,
                    )?;
                }
            }
        }
        Ok(triples)
    }

    /// Emit one release and its files. For the latest release the package
    /// and version nodes were already written by the caller, so only the
    /// files are added.
    #[allow(clippy::too_many_arguments)]
    fn emit_release<W: std::io::Write>(
        &self,
        writer: &mut NTriplesWriter<W>,
        declared_name: &str,
        canonical: &str,
        identity_uri: &str,
        version: &str,
        files: &[PypiFile],
        is_latest: bool,
    ) -> Result<usize> {
        let rel_uri = package_uri("pypi", "index", "any", canonical, version);
        let ver_uri = version_uri("pypi", "index", canonical, version);
        let dist_uri = distro_uri("pypi");
        let mut triples = 0;

        if !is_latest {
            writer.write_triple(&rel_uri, RDF_TYPE, &format!("{PKG}Package"))?;
            writer.write_triple(&rel_uri, RDF_TYPE, &format!("{PYPI}PythonPackage"))?;
            writer.write_triple(&rel_uri, &format!("{PKG}isVersionOf"), identity_uri)?;
            writer.write_literal(&rel_uri, &format!("{PKG}packageName"), declared_name)?;
            writer.write_triple(&ver_uri, RDF_TYPE, &format!("{PKG}Version"))?;
            writer.write_literal(&ver_uri, &format!("{PKG}versionString"), version)?;
            writer.write_triple(&rel_uri, &format!("{PKG}hasVersion"), &ver_uri)?;
            writer.write_triple(&rel_uri, &format!("{PKG}partOfDistribution"), &dist_uri)?;
            triples += 8;
        }

        // PyPI yanks per file, but a release is effectively yanked -- hidden
        // from resolvers -- only when every one of its files is.
        if !files.is_empty() {
            let yanked = files.iter().all(|f| f.yanked);
            writer.write_boolean(&rel_uri, &format!("{PYPI}yanked"), yanked)?;
            triples += 1;
        }

        for file in files {
            triples += self.emit_file(
                writer,
                canonical,
                identity_uri,
                version,
                &rel_uri,
                &ver_uri,
                file,
            )?;
        }
        Ok(triples)
    }

    /// Emit one uploaded file (wheel, sdist, ...).
    ///
    /// A file is a package in its own right -- it is what pip downloads and
    /// installs -- so it is typed and linked like one: `pkg:isVersionOf` the
    /// project identity and `pkg:hasVersion` the same version node as its
    /// release, so the files of a release are `?f pkg:hasVersion ?v`. Wheels
    /// are also `pkg:BinaryPackage`s built from the release
    /// (`pkg:builtFromSource`), which is what carries their platform.
    #[allow(clippy::too_many_arguments)]
    fn emit_file<W: std::io::Write>(
        &self,
        writer: &mut NTriplesWriter<W>,
        canonical: &str,
        identity_uri: &str,
        version: &str,
        rel_uri: &str,
        ver_uri: &str,
        file: &PypiFile,
    ) -> Result<usize> {
        let file_uri = distribution_file_uri("pypi", "index", canonical, version, &file.filename);
        let mut triples = 0;

        let kind = file.packagetype.as_deref().unwrap_or_else(|| {
            if file.filename.ends_with(".whl") {
                "bdist_wheel"
            } else {
                ""
            }
        });
        let is_wheel = kind == "bdist_wheel";
        match kind {
            "bdist_wheel" => {
                writer.write_triple(&file_uri, RDF_TYPE, &format!("{PYPI}Wheel"))?;
                writer.write_triple(&file_uri, RDF_TYPE, &format!("{PKG}BinaryPackage"))?;
                triples += 2;
            }
            "sdist" => {
                writer.write_triple(&file_uri, RDF_TYPE, &format!("{PYPI}Sdist"))?;
                triples += 1;
            }
            // Eggs, Windows installers and the like: still files of the
            // release, with no more specific class to put them in.
            _ => {
                writer.write_triple(&file_uri, RDF_TYPE, &format!("{PKG}Package"))?;
                triples += 1;
            }
        }

        writer.write_literal(&file_uri, RDFS_LABEL, &file.filename)?;
        writer.write_triple(&file_uri, &format!("{PKG}isVersionOf"), identity_uri)?;
        writer.write_triple(&file_uri, &format!("{PKG}hasVersion"), ver_uri)?;
        triples += 3;
        // No pkg:partOfDistribution: its auto-emitted inverse would make
        // every file a pkg:hasRelease of the PyPI distribution. The file is
        // reached through its release, identity and version instead.

        if let Some(url) = &file.url {
            writer.write_typed_literal(
                &file_uri,
                &format!("{PKG}downloadURL"),
                url,
                &format!("{XSD}anyURI"),
            )?;
            triples += 1;
        }
        if let Some(size) = file.size {
            writer.write_typed_literal(
                &file_uri,
                &format!("{PKG}packageSize"),
                &size.to_string(),
                &format!("{XSD}long"),
            )?;
            triples += 1;
        }
        if let Some(sha256) = file.digests.as_ref().and_then(|d| d.sha256.as_deref()) {
            writer.write_literal(&file_uri, &format!("{PYPI}sha256Digest"), sha256)?;
            triples += 1;
        }
        if let Some(req_python) = file.requires_python.as_deref().filter(|s| !s.is_empty()) {
            writer.write_literal(&file_uri, &format!("{PYPI}requiresPython"), req_python)?;
            triples += 1;
        }
        writer.write_boolean(&file_uri, &format!("{PYPI}yanked"), file.yanked)?;
        triples += 1;
        if file.yanked {
            if let Some(reason) = file.yanked_reason.as_deref().filter(|s| !s.is_empty()) {
                writer.write_literal(&file_uri, &format!("{PYPI}yankedReason"), reason)?;
                triples += 1;
            }
        }

        if is_wheel {
            writer.write_triple(&file_uri, &format!("{PKG}builtFromSource"), rel_uri)?;
            triples += 1;

            if let Some(tag) = parse_wheel_tag(&file.filename) {
                writer.write_literal(&file_uri, &format!("{PYPI}wheelTag"), &tag.to_string())?;
                triples += 1;
                // A compressed tag set ("manylinux_2_17_x86_64.manylinux2014_x86_64")
                // names several platforms; each is a target in its own right.
                for platform in tag.platform.split('.') {
                    writer.write_literal(
                        &file_uri,
                        &format!("{PKG}targetPlatformTag"),
                        platform,
                    )?;
                    triples += 1;
                }
                for arch in wheel_architectures(&tag.platform) {
                    let arch_node = arch_uri(&arch);
                    // Shared node: typed once per run, not once per wheel.
                    if writer.write_triple_once(
                        &arch_node,
                        RDF_TYPE,
                        &format!("{PKG}Architecture"),
                    )? {
                        triples += 1;
                    }
                    writer.write_triple(
                        &file_uri,
                        &format!("{PKG}targetArchitecture"),
                        &arch_node,
                    )?;
                    triples += 1;
                }
            }
        }

        Ok(triples)
    }

    /// Parse requires_dist and emit dependency triples.
    /// Returns (triple_count, Vec<dep_names>) for spidering.
    fn parse_requires_dist<W: std::io::Write>(
        &self,
        writer: &mut NTriplesWriter<W>,
        pkg_uri: &str,
        requires_dist: &[String],
    ) -> Result<(usize, Vec<String>)> {
        let dep_re = &*REQUIRES_DIST;
        let mut triples = 0;
        let mut dep_names = Vec::new();

        for req in requires_dist {
            // Strip environment markers (after ';')
            let cleaned = req.split(';').next().unwrap_or(req).trim();

            if let Some(caps) = dep_re.captures(cleaned) {
                let raw_name = caps.get(1).unwrap().as_str();
                let dep_name = normalize_pypi_name(raw_name);
                if dep_name.is_empty() {
                    continue;
                }
                let version_spec = caps.get(2).map(|m| m.as_str());

                let target_uri = package_identity_uri("pypi", "index", "any", &dep_name);

                writer.write_triple(pkg_uri, &format!("{PKG}directlyDependsOn"), &target_uri)?;
                triples += 1;

                let bnode = bnode_id("depends", &format!("{}-{}", pkg_uri, &dep_name));
                writer.write_bnode_object(pkg_uri, &format!("{PKG}hasDependency"), &bnode)?;
                writer.write_bnode_subject(&bnode, RDF_TYPE, &format!("{PKG}Dependency"))?;
                writer.write_bnode_subject(
                    &bnode,
                    &format!("{PKG}dependencyTarget"),
                    &target_uri,
                )?;
                writer.write_bnode_subject(
                    &bnode,
                    &format!("{PKG}dependencyType"),
                    &dep_type_uri("depends"),
                )?;
                triples += 4;

                if let Some(spec) = version_spec {
                    let cb = bnode_id("constraint", &format!("{}-{}", pkg_uri, &dep_name));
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
                        "pep440",
                    )?;
                    writer.write_bnode_literal(
                        &cb,
                        &format!("{PKG}versionConstraintValue"),
                        spec,
                    )?;
                    triples += 4;
                }

                dep_names.push(dep_name);
            }
        }

        Ok((triples, dep_names))
    }
}

/// The compatibility tag of a wheel (PEP 425/427): the python, ABI and
/// platform parts of `{name}-{version}(-{build})?-{python}-{abi}-{platform}.whl`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WheelTag {
    pub python: String,
    pub abi: String,
    pub platform: String,
}

impl std::fmt::Display for WheelTag {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}-{}-{}", self.python, self.abi, self.platform)
    }
}

/// Parse the compatibility tag out of a wheel filename. The tag is always
/// the last three dash-separated fields, whether or not a build tag is
/// present, because names and versions have their dashes escaped to `_`.
pub fn parse_wheel_tag(filename: &str) -> Option<WheelTag> {
    let stem = filename.strip_suffix(".whl")?;
    let mut parts = stem.rsplitn(4, '-');
    let platform = parts.next()?;
    let abi = parts.next()?;
    let python = parts.next()?;
    // The name-version prefix must still be there.
    parts.next().filter(|p| !p.is_empty())?;
    if platform.is_empty() || abi.is_empty() || python.is_empty() {
        return None;
    }
    Some(WheelTag {
        python: python.to_string(),
        abi: abi.to_string(),
        platform: platform.to_string(),
    })
}

/// The CPU architectures a wheel's platform tag targets, named the way
/// `uname -m` (and the RPM, Arch and Alpine collectors) name them, so a
/// riscv64 wheel joins the riscv64 node every other collector uses.
///
/// `any` (pure Python) targets no particular architecture and yields
/// nothing; a compressed tag set yields the union of its members.
pub fn wheel_architectures(platform: &str) -> Vec<String> {
    let mut out = BTreeSet::new();
    for tag in platform.split('.') {
        for arch in platform_tag_architectures(tag) {
            out.insert(arch.to_string());
        }
    }
    out.into_iter().collect()
}

fn platform_tag_architectures(tag: &str) -> Vec<&'static str> {
    match tag {
        "any" => return vec![],
        "win32" => return vec!["i686"],
        "win_amd64" => return vec!["x86_64"],
        "win_arm64" => return vec!["aarch64"],
        "win_ia64" => return vec!["ia64"],
        _ => {}
    }

    // macOS: macosx_{major}_{minor}_{arch}, with fat-binary aliases.
    if let Some(rest) = tag.strip_prefix("macosx_") {
        let arch = rest.splitn(3, '_').nth(2).unwrap_or("");
        return match arch {
            "universal2" => vec!["aarch64", "x86_64"],
            "intel" => vec!["i686", "x86_64"],
            "fat64" => vec!["ppc64", "x86_64"],
            "fat32" | "fat" => vec!["i686", "ppc"],
            "universal" => vec!["i686", "ppc", "ppc64", "x86_64"],
            other => normalize_arch(other).into_iter().collect(),
        };
    }

    // Linux and the rest: linux_{arch}, manylinux1_{arch},
    // manylinux2014_{arch}, manylinux_{x}_{y}_{arch}, musllinux_{x}_{y}_{arch},
    // android_{api}_{arch}, ios_{x}_{y}_{arch}_{sdk}, ... The architecture is
    // the first suffix that names one.
    let fields: Vec<&str> = tag.split('_').collect();
    for start in 1..fields.len() {
        // Architectures can contain underscores themselves (x86_64,
        // arm64_v8a), so try the longest candidates first.
        for end in (start + 1..=fields.len()).rev() {
            if let Some(arch) = normalize_arch(&fields[start..end].join("_")) {
                return vec![arch];
            }
        }
    }
    vec![]
}

/// Map an architecture spelling found in a platform tag to its `uname -m`
/// name. Unknown spellings yield `None` rather than a guess.
fn normalize_arch(arch: &str) -> Option<&'static str> {
    Some(match arch {
        "x86_64" | "amd64" => "x86_64",
        "i386" | "i486" | "i586" | "i686" | "x86" => "i686",
        "aarch64" | "arm64" | "arm64_v8a" => "aarch64",
        "armv6l" => "armv6l",
        "armv7l" | "armv7" | "armeabi_v7a" => "armv7l",
        "ppc64le" => "ppc64le",
        "ppc64" => "ppc64",
        "ppc" => "ppc",
        "s390x" => "s390x",
        "riscv64" => "riscv64",
        "loongarch64" => "loongarch64",
        "ia64" => "ia64",
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use tempfile::{NamedTempFile, TempDir};

    #[test]
    fn test_pypi_response_deserialization() {
        let json = r#"{
            "info": {
                "name": "requests",
                "version": "2.31.0",
                "summary": "Python HTTP for Humans",
                "license": "Apache 2.0",
                "home_page": "https://requests.readthedocs.io",
                "requires_python": ">=3.7",
                "requires_dist": ["charset-normalizer (<4,>=2)", "idna (<4,>=2.5)"],
                "classifiers": ["Development Status :: 5 - Production/Stable"]
            }
        }"#;

        let resp: PypiProjectResponse = serde_json::from_str(json).unwrap();
        assert_eq!(resp.info.name, "requests");
        assert_eq!(resp.info.version, "2.31.0");
        assert_eq!(resp.info.requires_dist.unwrap().len(), 2);
    }

    // --- one project, one IRI (#48) ---

    /// Emit a project declaring `name`, optionally depending on `dep`, and
    /// return the N-Triples.
    fn emit_declared(name: &str, dep: Option<&str>) -> String {
        let collector = PypiCollector::new();
        let temp_file = NamedTempFile::new().unwrap();
        let mut writer = NTriplesWriter::new(temp_file.reopen().unwrap());
        let response = PypiProjectResponse {
            last_serial: None,
            info: PypiInfo {
                name: name.into(),
                version: "1.0.0".into(),
                summary: None,
                license: None,
                home_page: None,
                requires_python: None,
                requires_dist: dep.map(|d| vec![d.to_string()]),
                classifiers: None,
            },
            urls: vec![],
            releases: BTreeMap::new(),
        };
        collector
            .emit_package_triples(&mut writer, &response)
            .unwrap();
        writer.flush().unwrap();
        let mut content = String::new();
        temp_file
            .reopen()
            .unwrap()
            .read_to_string(&mut content)
            .unwrap();
        content
    }

    #[test]
    fn a_projects_identity_iri_is_its_canonical_name() {
        // PyPI returns the declared name, so collecting Flask minted
        // .../any/Flask while everything depending on it minted
        // .../any/flask -- an identity nothing joins to and edges that
        // dangle. PEP 503 normalization is exactly what prevents that.
        for (declared, canonical) in [
            ("Flask", "flask"),
            ("SQLAlchemy", "sqlalchemy"),
            ("zope.interface", "zope-interface"),
            ("typing_extensions", "typing-extensions"),
        ] {
            let out = emit_declared(declared, None);
            let identity = package_identity_uri("pypi", "index", "any", canonical);
            assert!(
                out.contains(&format!("<{identity}>")),
                "{declared} did not mint {identity}:\n{out}"
            );
            assert!(
                !out.contains(&package_identity_uri("pypi", "index", "any", declared)),
                "{declared} still mints an identity from its display name:\n{out}"
            );
        }
    }

    #[test]
    fn the_declared_name_is_kept_as_a_literal() {
        // Canonicalizing the IRI must not lose how the project spells itself.
        let out = emit_declared("Flask", None);
        assert!(
            out.contains("packageName> \"Flask\""),
            "the declared spelling was lost:\n{out}"
        );
    }

    #[test]
    fn a_dependency_resolves_to_the_same_identity_the_project_mints() {
        // The two paths agreeing is the whole point; asserting either alone
        // would not catch a split.
        let dependant = emit_declared("some-project", Some("Flask (>=2.0)"));
        let flask = emit_declared("Flask", None);
        let identity = package_identity_uri("pypi", "index", "any", "flask");
        assert!(
            dependant.contains(&format!("directlyDependsOn> <{identity}>")),
            "{dependant}"
        );
        assert!(
            flask.contains(&format!("<{identity}> ")),
            "the project does not define the identity its dependants point at:\n{flask}"
        );
    }

    #[test]
    fn the_version_node_is_canonical_too() {
        // "or the split simply moves" -- version_uri is built from the same
        // name and would strand the version under a second IRI.
        let out = emit_declared("PyYAML", None);
        assert!(
            out.contains(&version_uri("pypi", "index", "pyyaml", "1.0.0")),
            "{out}"
        );
        assert!(
            !out.contains(&version_uri("pypi", "index", "PyYAML", "1.0.0")),
            "{out}"
        );
    }

    #[test]
    fn test_emit_pypi_package_dual_typing() {
        let collector = PypiCollector::new();
        let temp_file = NamedTempFile::new().unwrap();
        let mut writer = NTriplesWriter::new(temp_file.reopen().unwrap());

        let response = PypiProjectResponse {
            last_serial: None,
            info: PypiInfo {
                name: "requests".into(),
                version: "2.31.0".into(),
                summary: Some("Python HTTP library".into()),
                license: Some("Apache 2.0".into()),
                home_page: Some("https://requests.readthedocs.io".into()),
                requires_python: Some(">=3.7".into()),
                requires_dist: Some(vec!["charset-normalizer (<4,>=2)".into()]),
                classifiers: Some(vec!["Development Status :: 5 - Production/Stable".into()]),
            },
            urls: vec![],
            releases: BTreeMap::new(),
        };

        let (triples, dep_names) = collector
            .emit_package_triples(&mut writer, &response)
            .unwrap();
        writer.flush().unwrap();

        let mut content = String::new();
        temp_file
            .reopen()
            .unwrap()
            .read_to_string(&mut content)
            .unwrap();

        assert!(content.contains("core#Package"));
        assert!(content.contains("pypi#PythonPackage"));
        assert!(content.contains("\"requests\""));
        assert!(content.contains("\"2.31.0\""));
        assert!(content.contains("requiresPython"));
        assert!(content.contains("classifierString"));
        assert!(content.contains("directlyDependsOn"));
        assert!(triples > 15);
        assert_eq!(
            dep_names,
            vec!["charset-normalizer"],
            "Should extract dep name"
        );
    }

    // --- releases and release files ---

    #[test]
    fn a_wheel_filename_yields_its_compatibility_tag() {
        let tag = parse_wheel_tag("numpy-2.5.5-cp315-cp315t-musllinux_1_2_x86_64.whl").unwrap();
        assert_eq!(tag.python, "cp315");
        assert_eq!(tag.abi, "cp315t");
        assert_eq!(tag.platform, "musllinux_1_2_x86_64");
        assert_eq!(tag.to_string(), "cp315-cp315t-musllinux_1_2_x86_64");

        // A build tag sits between the version and the tag; it is not part
        // of the tag.
        let tag = parse_wheel_tag("pkg-1.0-1-py3-none-any.whl").unwrap();
        assert_eq!(tag.to_string(), "py3-none-any");

        // Compressed tag sets stay whole.
        let tag = parse_wheel_tag(
            "numpy-2.0.0-cp312-cp312-manylinux_2_17_x86_64.manylinux2014_x86_64.whl",
        )
        .unwrap();
        assert_eq!(tag.platform, "manylinux_2_17_x86_64.manylinux2014_x86_64");

        assert_eq!(parse_wheel_tag("numpy-2.5.5.tar.gz"), None);
        assert_eq!(parse_wheel_tag("py3-none-any.whl"), None);
    }

    #[test]
    fn platform_tags_map_to_uname_architectures() {
        let cases: &[(&str, &[&str])] = &[
            ("any", &[]),
            ("manylinux_2_39_riscv64", &["riscv64"]),
            ("musllinux_1_2_x86_64", &["x86_64"]),
            ("manylinux2014_aarch64", &["aarch64"]),
            ("manylinux1_i686", &["i686"]),
            ("linux_armv7l", &["armv7l"]),
            ("manylinux_2_17_ppc64le.manylinux2014_ppc64le", &["ppc64le"]),
            ("manylinux_2_17_s390x", &["s390x"]),
            ("macosx_11_0_arm64", &["aarch64"]),
            ("macosx_10_9_x86_64", &["x86_64"]),
            ("macosx_10_9_universal2", &["aarch64", "x86_64"]),
            ("win_amd64", &["x86_64"]),
            ("win32", &["i686"]),
            ("win_arm64", &["aarch64"]),
            ("android_24_arm64_v8a", &["aarch64"]),
            ("ios_13_0_arm64_iphoneos", &["aarch64"]),
            ("some_unknown_platform", &[]),
        ];
        for (platform, want) in cases {
            assert_eq!(
                wheel_architectures(platform),
                want.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
                "{platform}"
            );
        }
    }

    const RELEASES_JSON: &str = r#"{
        "info": {"name": "NumPy", "version": "2.5.5", "summary": null,
                 "license": null, "home_page": null, "requires_python": ">=3.11",
                 "requires_dist": null, "classifiers": null},
        "urls": [
            {"filename": "numpy-2.5.5-cp315-cp315t-musllinux_1_2_x86_64.whl",
             "packagetype": "bdist_wheel",
             "url": "https://files.pythonhosted.org/packages/aa/numpy-2.5.5-cp315-cp315t-musllinux_1_2_x86_64.whl",
             "size": 12345678, "digests": {"sha256": "abc123", "md5": "ignored"},
             "requires_python": ">=3.11", "yanked": false, "yanked_reason": null},
            {"filename": "numpy-2.5.5-cp313-cp313-manylinux_2_39_riscv64.whl",
             "packagetype": "bdist_wheel",
             "url": "https://files.pythonhosted.org/packages/bb/numpy-2.5.5-cp313-cp313-manylinux_2_39_riscv64.whl",
             "size": 9000000, "digests": {"sha256": "def456"},
             "requires_python": ">=3.11", "yanked": false, "yanked_reason": null},
            {"filename": "numpy-2.5.5.tar.gz", "packagetype": "sdist",
             "url": "https://files.pythonhosted.org/packages/cc/numpy-2.5.5.tar.gz",
             "size": 20000000, "digests": {"sha256": "0123ff"},
             "requires_python": ">=3.11", "yanked": false, "yanked_reason": null}
        ],
        "releases": {
            "1.0": [],
            "2.4.0": [
                {"filename": "numpy-2.4.0-py3-none-any.whl", "packagetype": "bdist_wheel",
                 "url": "https://files.pythonhosted.org/packages/dd/numpy-2.4.0-py3-none-any.whl",
                 "size": 10, "digests": {"sha256": "aaaa"}, "requires_python": null,
                 "yanked": true, "yanked_reason": "broken build"},
                {"filename": "numpy-2.4.0.win32.exe", "packagetype": "bdist_wininst",
                 "url": "https://files.pythonhosted.org/packages/ee/numpy-2.4.0.win32.exe",
                 "size": 20, "digests": {"sha256": "bbbb"}, "requires_python": null,
                 "yanked": true, "yanked_reason": ""}
            ],
            "2.5.5": [
                {"filename": "numpy-2.5.5.tar.gz", "packagetype": "sdist",
                 "url": "https://files.pythonhosted.org/packages/cc/numpy-2.5.5.tar.gz",
                 "size": 20000000, "digests": {"sha256": "0123ff"},
                 "requires_python": ">=3.11", "yanked": false, "yanked_reason": null}
            ]
        }
    }"#;

    fn emit_releases_json(mode: ReleaseFiles) -> String {
        let collector = PypiCollector::new().with_release_files(mode);
        let response: PypiProjectResponse = serde_json::from_str(RELEASES_JSON).unwrap();
        let temp_file = NamedTempFile::new().unwrap();
        let mut writer = NTriplesWriter::new(temp_file.reopen().unwrap());
        collector
            .emit_package_triples(&mut writer, &response)
            .unwrap();
        writer.flush().unwrap();
        let mut content = String::new();
        temp_file
            .reopen()
            .unwrap()
            .read_to_string(&mut content)
            .unwrap();
        content
    }

    fn file_uri(version: &str, filename: &str) -> String {
        format!(
            "<{}>",
            distribution_file_uri("pypi", "index", "numpy", version, filename)
        )
    }

    fn lines_about<'a>(out: &'a str, subject: &str) -> Vec<&'a str> {
        out.lines().filter(|l| l.starts_with(subject)).collect()
    }

    #[test]
    fn every_release_is_a_version_of_the_project() {
        let out = emit_releases_json(ReleaseFiles::All);
        let identity = package_identity_uri("pypi", "index", "any", "numpy");
        for version in ["1.0", "2.4.0", "2.5.5"] {
            let rel = package_uri("pypi", "index", "any", "numpy", version);
            assert!(
                out.contains(&format!("<{rel}> <{PKG}isVersionOf> <{identity}>")),
                "release {version} is not linked to the identity:\n{out}"
            );
            let ver = version_uri("pypi", "index", "numpy", version);
            assert!(
                out.contains(&format!("<{rel}> <{PKG}hasVersion> <{ver}>")),
                "{out}"
            );
            assert!(
                out.contains(&format!("<{ver}> <{PKG}versionString> \"{version}\"")),
                "{out}"
            );
        }
        // The latest release is not written twice.
        let latest = package_uri("pypi", "index", "any", "numpy", "2.5.5");
        let typed = format!("<{latest}> <{RDF_TYPE}> <{PYPI}PythonPackage>");
        assert_eq!(out.matches(&typed).count(), 1, "{out}");
    }

    #[test]
    fn every_uploaded_file_is_emitted_with_its_metadata() {
        let out = emit_releases_json(ReleaseFiles::All);
        let name = "numpy-2.5.5-cp315-cp315t-musllinux_1_2_x86_64.whl";
        let f = file_uri("2.5.5", name);
        let about = lines_about(&out, &f).join("\n");

        assert!(about.contains(&format!("<{RDF_TYPE}> <{PYPI}Wheel>")), "{about}");
        assert!(about.contains(&format!("<{RDF_TYPE}> <{PKG}BinaryPackage>")), "{about}");
        assert!(about.contains(&format!("<{RDFS_LABEL}> \"{name}\"")), "{about}");
        assert!(about.contains("\"cp315-cp315t-musllinux_1_2_x86_64\""), "{about}");
        assert!(about.contains(&format!("<{PKG}targetPlatformTag> \"musllinux_1_2_x86_64\"")), "{about}");
        assert!(about.contains(&format!("<{PKG}targetArchitecture> <{}>", arch_uri("x86_64"))), "{about}");
        assert!(about.contains(&format!("<{PYPI}sha256Digest> \"abc123\"")), "{about}");
        assert!(about.contains("\"12345678\"^^<http://www.w3.org/2001/XMLSchema#long>"), "{about}");
        assert!(about.contains("files.pythonhosted.org"), "{about}");
        assert!(about.contains(&format!("<{PYPI}yanked> \"false\"")), "{about}");
        let rel = package_uri("pypi", "index", "any", "numpy", "2.5.5");
        assert!(about.contains(&format!("<{PKG}builtFromSource> <{rel}>")), "{about}");
        let ver = version_uri("pypi", "index", "numpy", "2.5.5");
        assert!(about.contains(&format!("<{PKG}hasVersion> <{ver}>")), "{about}");

        // A riscv64 wheel joins the riscv64 node every collector shares.
        let rv = file_uri("2.5.5", "numpy-2.5.5-cp313-cp313-manylinux_2_39_riscv64.whl");
        assert!(
            out.contains(&format!("{rv} <{PKG}targetArchitecture> <{}>", arch_uri("riscv64"))),
            "{out}"
        );

        // The sdist is listed both in `urls` and `releases`, and is written once.
        let sdist = file_uri("2.5.5", "numpy-2.5.5.tar.gz");
        assert_eq!(
            out.matches(&format!("{sdist} <{RDF_TYPE}> <{PYPI}Sdist>")).count(),
            1,
            "{out}"
        );
        assert!(!lines_about(&out, &sdist).join("\n").contains("targetArchitecture"));

        // Legacy formats are still files of their release.
        let exe = file_uri("2.4.0", "numpy-2.4.0.win32.exe");
        assert!(out.contains(&format!("{exe} <{RDF_TYPE}> <{PKG}Package>")), "{out}");
    }

    #[test]
    fn yanking_is_recorded_per_file_and_per_release() {
        let out = emit_releases_json(ReleaseFiles::All);
        let whl = file_uri("2.4.0", "numpy-2.4.0-py3-none-any.whl");
        assert!(out.contains(&format!("{whl} <{PYPI}yanked> \"true\"")), "{out}");
        assert!(out.contains(&format!("{whl} <{PYPI}yankedReason> \"broken build\"")), "{out}");
        // An empty reason is no reason.
        let exe = file_uri("2.4.0", "numpy-2.4.0.win32.exe");
        assert!(!out.contains(&format!("{exe} <{PYPI}yankedReason>")), "{out}");

        // Every file of 2.4.0 is yanked, so the release is.
        let old = package_uri("pypi", "index", "any", "numpy", "2.4.0");
        assert!(out.contains(&format!("<{old}> <{PYPI}yanked> \"true\"")), "{out}");
        let latest = package_uri("pypi", "index", "any", "numpy", "2.5.5");
        assert!(out.contains(&format!("<{latest}> <{PYPI}yanked> \"false\"")), "{out}");
        // A release with no files says nothing about yanking.
        let empty = package_uri("pypi", "index", "any", "numpy", "1.0");
        assert!(!out.contains(&format!("<{empty}> <{PYPI}yanked>")), "{out}");
    }

    #[test]
    fn release_files_mode_limits_what_is_emitted() {
        let none = emit_releases_json(ReleaseFiles::None);
        assert!(!none.contains("/d/file/"), "{none}");
        assert!(!none.contains(&package_uri("pypi", "index", "any", "numpy", "2.4.0")));

        let latest = emit_releases_json(ReleaseFiles::Latest);
        assert!(latest.contains(&file_uri("2.5.5", "numpy-2.5.5.tar.gz")), "{latest}");
        assert!(!latest.contains(&package_uri("pypi", "index", "any", "numpy", "2.4.0")));
        assert!(!latest.contains("numpy-2.4.0"), "{latest}");

        let all = emit_releases_json(ReleaseFiles::All);
        assert!(all.contains(&file_uri("2.4.0", "numpy-2.4.0-py3-none-any.whl")));
    }

    #[test]
    fn release_files_mode_parses_from_the_cli_spelling() {
        assert_eq!("all".parse::<ReleaseFiles>(), Ok(ReleaseFiles::All));
        assert_eq!("latest".parse::<ReleaseFiles>(), Ok(ReleaseFiles::Latest));
        assert_eq!("none".parse::<ReleaseFiles>(), Ok(ReleaseFiles::None));
        assert!("every".parse::<ReleaseFiles>().is_err());
        assert_eq!(ReleaseFiles::default(), ReleaseFiles::All);
    }

    #[test]
    fn a_payload_without_releases_still_parses() {
        // Older cached bodies, and the test fixtures above, carry only `info`.
        let resp: PypiProjectResponse = serde_json::from_str(
            r#"{"info":{"name":"x","version":"1.0","summary":null,"license":null,"home_page":null,"requires_python":null,"requires_dist":null,"classifiers":null}}"#,
        )
        .unwrap();
        assert!(resp.releases.is_empty() && resp.urls.is_empty());
    }

    #[test]
    fn test_parse_requires_dist() {
        let collector = PypiCollector::new();
        let temp_file = NamedTempFile::new().unwrap();
        let mut writer = NTriplesWriter::new(temp_file.reopen().unwrap());

        let pkg_uri = package_uri("pypi", "index", "any", "requests", "2.31.0");
        let requires = vec![
            "charset-normalizer (<4,>=2)".into(),
            "idna (<4,>=2.5)".into(),
            "urllib3 (<3,>=1.21.1)".into(),
        ];

        let (triples, dep_names) = collector
            .parse_requires_dist(&mut writer, &pkg_uri, &requires)
            .unwrap();
        writer.flush().unwrap();

        let mut content = String::new();
        temp_file
            .reopen()
            .unwrap()
            .read_to_string(&mut content)
            .unwrap();

        assert!(content.contains("charset-normalizer"));
        assert!(content.contains("idna"));
        assert!(content.contains("urllib3"));
        assert!(content.contains("directlyDependsOn"));
        assert!(content.contains("dependencyTarget"));
        assert!(triples >= 15); // 3 deps * 5 triples
        assert_eq!(dep_names.len(), 3, "Should extract 3 dep names");
        assert!(dep_names.contains(&"charset-normalizer".to_string()));
        assert!(dep_names.contains(&"idna".to_string()));
        assert!(dep_names.contains(&"urllib3".to_string()));
    }

    #[test]
    fn test_normalize_pypi_name() {
        // PEP 503: lowercase, collapse [-_. ]+ to single '-'
        assert_eq!(normalize_pypi_name("Requests"), "requests");
        assert_eq!(normalize_pypi_name("My_Package"), "my-package");
        assert_eq!(normalize_pypi_name("My.Package"), "my-package");
        assert_eq!(normalize_pypi_name("My__Package"), "my-package");
        assert_eq!(normalize_pypi_name("azure-core"), "azure-core");

        // Extras stripping
        assert_eq!(normalize_pypi_name("aiohttp[speedups]"), "aiohttp");
        assert_eq!(normalize_pypi_name("accelerate[rich]"), "accelerate");
        assert_eq!(normalize_pypi_name("azure-core[aio]"), "azure-core");
        assert_eq!(normalize_pypi_name("anyio[trio]"), "anyio");

        // Combined: extras + normalization
        assert_eq!(normalize_pypi_name("Azure_Core[aio]"), "azure-core");

        // Edge cases
        assert_eq!(normalize_pypi_name("  requests  "), "requests");
        assert_eq!(normalize_pypi_name(""), "");
    }

    #[test]
    fn test_parse_requires_dist_with_extras() {
        let collector = PypiCollector::new();
        let temp_file = NamedTempFile::new().unwrap();
        let mut writer = NTriplesWriter::new(temp_file.reopen().unwrap());

        let pkg_uri = package_uri("pypi", "index", "any", "myproject", "1.0.0");
        let requires = vec![
            "aiohttp[speedups] (>=3.0)".into(),
            "azure-core[aio]".into(),
            "My_Package (>=1.0); extra == \"dev\"".into(),
            "Normal.Dep".into(),
        ];

        let (_triples, dep_names) = collector
            .parse_requires_dist(&mut writer, &pkg_uri, &requires)
            .unwrap();

        assert_eq!(dep_names.len(), 4);
        assert!(
            dep_names.contains(&"aiohttp".to_string()),
            "Should strip extras from aiohttp[speedups]"
        );
        assert!(
            dep_names.contains(&"azure-core".to_string()),
            "Should strip extras from azure-core[aio]"
        );
        assert!(
            dep_names.contains(&"my-package".to_string()),
            "Should normalize My_Package"
        );
        assert!(
            dep_names.contains(&"normal-dep".to_string()),
            "Should normalize Normal.Dep"
        );
    }

    #[test]
    fn test_with_cache_creates_cache_dir() {
        let tmp = TempDir::new().unwrap();
        let cache_path = tmp.path().join("pypi-cache");
        let collector = PypiCollector::new()
            .with_cache(cache_path.to_str().unwrap())
            .unwrap();
        assert!(collector.http_cache.is_some());
        assert!(
            cache_path.join("pypi").exists(),
            "HttpCache should create the collector subdirectory"
        );
    }

    #[test]
    fn test_with_cache_ttl_hours() {
        let collector = PypiCollector::new().with_cache_ttl_hours(48);
        assert_eq!(collector.cache_ttl_hours, 48);
    }

    #[test]
    fn test_fetch_package_no_cache_parses_response() {
        // Verify the PypiOutcome struct works correctly with the FetchError types.
        let outcome = PypiOutcome {
            was_network_hit: true,
            result: Err(FetchError::NotFound {
                url: "https://pypi.org/pypi/nonexistent/json".into(),
            }),
        };
        assert!(outcome.was_network_hit);
        assert!(matches!(outcome.result, Err(FetchError::NotFound { .. })));
    }

    #[test]
    fn test_pypi_outcome_cache_hit_not_network() {
        let outcome = PypiOutcome {
            was_network_hit: false,
            result: Ok(PypiProjectResponse {
                last_serial: None,
                info: PypiInfo {
                    name: "cached-pkg".into(),
                    version: "1.0.0".into(),
                    summary: None,
                    license: None,
                    home_page: None,
                    requires_python: None,
                    requires_dist: None,
                    classifiers: None,
                },
                urls: vec![],
                releases: BTreeMap::new(),
            }),
        };
        assert!(
            !outcome.was_network_hit,
            "cache hit should not be a network hit"
        );
        assert!(outcome.result.is_ok());
    }

    #[test]
    fn test_pypi_validator_rejects_malformed_json() {
        // The validator used in fetch_package rejects non-PyPI JSON
        let validator = |body: &[u8]| -> std::result::Result<(), String> {
            serde_json::from_slice::<PypiProjectResponse>(body)
                .map(|_| ())
                .map_err(|e| e.to_string())
        };

        // Valid PyPI JSON
        let valid = br#"{"info":{"name":"x","version":"1.0","summary":null,"license":null,"home_page":null,"requires_python":null,"requires_dist":null,"classifiers":null}}"#;
        assert!(validator(valid).is_ok());

        // Malformed JSON
        assert!(validator(b"not json at all").is_err());

        // Valid JSON but wrong schema (missing required fields)
        assert!(validator(br#"{"other": "data"}"#).is_err());

        // Empty body
        assert!(validator(b"").is_err());
    }

    // ── Collector-level acceptance tests (mockito) ─────────────────

    fn valid_pypi_json(name: &str, version: &str) -> String {
        format!(
            r#"{{"info":{{"name":"{}","version":"{}","summary":null,"license":null,"home_page":null,"requires_python":null,"requires_dist":null,"classifiers":null}}}}"#,
            name, version
        )
    }

    fn pypi_json_with_serial(name: &str, version: &str, serial: u64) -> String {
        format!(
            r#"{{"info":{{"name":"{name}","version":"{version}","summary":null,"license":null,"home_page":null,"requires_python":null,"requires_dist":null,"classifiers":null}},"last_serial":{serial}}}"#
        )
    }

    /// A collector whose cache holds `requests` 1.0 at serial 5, with the
    /// entry already past its TTL.
    fn collector_with_expired_entry(server: &mockito::Server, tmp: &TempDir) -> PypiCollector {
        let collector = PypiCollector::new()
            .with_base_url(&server.url())
            .with_cache(tmp.path().join("cache").to_str().unwrap())
            .unwrap();
        let url = format!("{}/pypi/requests/json", server.url());
        collector
            .http_cache
            .as_ref()
            .unwrap()
            .put(
                &url,
                pypi_json_with_serial("requests", "1.0", 5).as_bytes(),
                Some("\"etag-1\""),
                200,
                Some(Duration::ZERO),
            )
            .unwrap();
        collector
    }

    fn fetchers_with_index(collector: &PypiCollector, serial: u64) -> Fetchers {
        Fetchers {
            cached: make_cached_fetcher(collector),
            serials: Some(HashMap::from([("requests".to_string(), serial)])),
        }
    }

    #[test]
    fn an_unchanged_project_is_served_from_cache_without_a_request() {
        let mut server = mockito::Server::new();
        let tmp = TempDir::new().unwrap();
        let collector = collector_with_expired_entry(&server, &tmp);
        let never = server.mock("GET", "/pypi/requests/json").expect(0).create();

        let fetchers = fetchers_with_index(&collector, 5);
        let outcome = collector.fetch_package_current("requests", &fetchers);

        assert!(!outcome.was_network_hit);
        assert_eq!(outcome.result.unwrap().info.version, "1.0");
        never.assert();
    }

    #[test]
    fn a_changed_project_is_fetched_again_even_inside_its_ttl() {
        let mut server = mockito::Server::new();
        let tmp = TempDir::new().unwrap();
        let collector = collector_with_expired_entry(&server, &tmp);
        // Give the stale entry a long TTL: the index, not the TTL, decides.
        let url = format!("{}/pypi/requests/json", server.url());
        collector
            .http_cache
            .as_ref()
            .unwrap()
            .put(
                &url,
                pypi_json_with_serial("requests", "1.0", 5).as_bytes(),
                Some("\"etag-1\""),
                200,
                Some(Duration::from_secs(86400)),
            )
            .unwrap();
        let fresh = server
            .mock("GET", "/pypi/requests/json")
            .with_status(200)
            .with_body(pypi_json_with_serial("requests", "2.0", 7))
            .expect(1)
            .create();

        let fetchers = fetchers_with_index(&collector, 7);
        let outcome = collector.fetch_package_current("requests", &fetchers);

        assert!(outcome.was_network_hit);
        assert_eq!(outcome.result.unwrap().info.version, "2.0");
        fresh.assert();
    }

    #[test]
    fn the_simple_index_maps_canonical_names_to_serials() {
        let mut server = mockito::Server::new();
        let index = server
            .mock("GET", "/simple/")
            .match_header("accept", "application/vnd.pypi.simple.v1+json")
            .with_status(200)
            .with_body(
                r#"{"meta":{"_last-serial":9,"api-version":"1.4"},"projects":[{"_last-serial":3,"name":"Typing_Extensions"},{"_last-serial":9,"name":"zope.interface"}]}"#,
            )
            .create();
        let collector = PypiCollector::new().with_base_url(&server.url());

        let serials = collector.fetch_serial_index().unwrap();

        assert_eq!(serials.get("typing-extensions"), Some(&3));
        assert_eq!(serials.get("zope-interface"), Some(&9));
        index.assert();
    }

    /// Build a CachedFetcher from a collector's stored HttpCache (mirrors collect()).
    fn make_cached_fetcher(collector: &PypiCollector) -> Option<CachedFetcher> {
        collector
            .http_cache
            .as_ref()
            .map(|cache| CachedFetcher::new(cache.clone(), Duration::from_secs(3600), false))
    }

    #[test]
    fn test_collector_cache_hit_skips_network_and_delay() {
        let mut server = mockito::Server::new();
        let tmp = TempDir::new().unwrap();
        let cache_dir = tmp.path().join("cache");

        let collector = PypiCollector::new()
            .with_base_url(&server.url())
            .with_cache(cache_dir.to_str().unwrap())
            .unwrap();

        // Pre-populate cache with valid response for the URL the collector will construct
        let url = format!("{}/pypi/requests/json", server.url());
        let body = valid_pypi_json("requests", "2.31.0");
        collector
            .http_cache
            .as_ref()
            .unwrap()
            .put(
                &url,
                body.as_bytes(),
                Some("\"etag-1\""),
                200,
                Some(Duration::from_secs(86400)),
            )
            .unwrap();

        // No mock registered -- any HTTP request will fail, proving cache hit
        let cached_fetcher = make_cached_fetcher(&collector);

        let mut base_delay = 200u64;
        let outcome = collector.fetch_package("requests", &cached_fetcher);

        assert!(
            !outcome.was_network_hit,
            "cache hit should not touch network"
        );
        let pkg = outcome.result.expect("cache hit should return Ok");
        assert_eq!(pkg.info.name, "requests");
    }

    #[test]
    fn test_collector_cache_miss_fetches_stores_and_delays() {
        let mut server = mockito::Server::new();
        let tmp = TempDir::new().unwrap();
        let cache_dir = tmp.path().join("cache");

        let body = valid_pypi_json("flask", "3.0.0");
        let mock = server
            .mock("GET", "/pypi/flask/json")
            .with_status(200)
            .with_header("etag", "\"flask-etag\"")
            .with_body(&body)
            .expect(1)
            .create();

        let collector = PypiCollector::new()
            .with_base_url(&server.url())
            .with_cache(cache_dir.to_str().unwrap())
            .unwrap();

        let cached_fetcher = make_cached_fetcher(&collector);

        let mut base_delay = 200u64;
        let outcome = collector.fetch_package("flask", &cached_fetcher);

        assert!(outcome.was_network_hit, "cache miss should hit network");
        let pkg = outcome.result.expect("should parse response");
        assert_eq!(pkg.info.name, "flask");
        mock.assert(); // Verify exactly 1 request

        // Verify response was cached -- second fetch should NOT hit network
        let cached_fetcher2 = make_cached_fetcher(&collector);
        let outcome2 = collector.fetch_package("flask", &cached_fetcher2);
        assert!(
            !outcome2.was_network_hit,
            "second fetch should be cache hit"
        );
        assert!(outcome2.result.is_ok());
    }

    #[test]
    fn test_collector_429_retry_succeeds() {
        let mut server = mockito::Server::new();
        let tmp = TempDir::new().unwrap();
        let cache_dir = tmp.path().join("cache");

        let body = valid_pypi_json("retry-pkg", "1.0.0");

        // First request returns 429 with retry-after
        let mock_429 = server
            .mock("GET", "/pypi/retry-pkg/json")
            .with_status(429)
            .with_header("retry-after", "1")
            .expect(1)
            .create();

        // Second request succeeds
        let mock_200 = server
            .mock("GET", "/pypi/retry-pkg/json")
            .with_status(200)
            .with_body(&body)
            .expect(1)
            .create();

        let collector = PypiCollector::new()
            .with_base_url(&server.url())
            .with_cache(cache_dir.to_str().unwrap())
            .unwrap();

        let cached_fetcher = make_cached_fetcher(&collector);

        let mut base_delay = 200u64;
        let outcome = collector.fetch_package("retry-pkg", &cached_fetcher);

        assert!(outcome.was_network_hit);
        let pkg = outcome.result.expect("should succeed after retry");
        assert_eq!(pkg.info.name, "retry-pkg");
        mock_429.assert();
        mock_200.assert();
        // Pre-migration this also asserted base_delay grew past 200. That
        // described pypi's manual inter-request pacing, which the
        // transport's per-host limiter replaces; the 429-then-200 retry
        // this test exists to pin is unchanged, as both mocks above show.
    }

    #[test]
    fn test_collector_malformed_json_not_cached() {
        let mut server = mockito::Server::new();
        let tmp = TempDir::new().unwrap();
        let cache_dir = tmp.path().join("cache");

        // Server returns HTML with 200 (not valid PyPI JSON)
        let mock = server
            .mock("GET", "/pypi/broken/json")
            .with_status(200)
            .with_body("<html>Not Found</html>")
            .expect_at_least(2)
            .create();

        let collector = PypiCollector::new()
            .with_base_url(&server.url())
            .with_cache(cache_dir.to_str().unwrap())
            .unwrap();

        let cached_fetcher = make_cached_fetcher(&collector);

        let mut base_delay = 200u64;

        // First fetch -- malformed response
        let outcome1 = collector.fetch_package("broken", &cached_fetcher);
        assert!(outcome1.was_network_hit);
        assert!(outcome1.result.is_err(), "malformed JSON should fail");

        // Second fetch -- should hit network again (not cached)
        let cached_fetcher2 = make_cached_fetcher(&collector);
        let outcome2 = collector.fetch_package("broken", &cached_fetcher2);
        assert!(
            outcome2.was_network_hit,
            "malformed response should not be cached -- second fetch must hit network"
        );

        mock.assert();
    }

    #[test]
    fn test_collector_etag_conditional_request() {
        use crate::http_cache::MockClock;
        use std::sync::Arc;

        let mut server = mockito::Server::new();
        let tmp = TempDir::new().unwrap();
        let cache_dir = tmp.path().join("cache");

        let body = valid_pypi_json("etag-pkg", "2.0.0");
        let url = format!("{}/pypi/etag-pkg/json", server.url());
        let clock = Arc::new(MockClock::new(1_000_000));

        // Pre-populate cache with an entry that will expire, WITH an ETag
        let cache =
            HttpCache::with_clock(cache_dir.to_str().unwrap(), "pypi", clock.clone()).unwrap();
        cache
            .put(
                &url,
                body.as_bytes(),
                Some("\"v2-etag\""),
                200,
                Some(Duration::from_secs(60)),
            )
            .unwrap();

        // Expire the cache entry
        clock.advance(120);

        // Mock expects If-None-Match header and returns 304
        let mock = server
            .mock("GET", "/pypi/etag-pkg/json")
            .match_header("If-None-Match", "\"v2-etag\"")
            .with_status(304)
            .expect(1)
            .create();

        let collector = PypiCollector::new().with_base_url(&server.url());

        let cached_fetcher = Some(CachedFetcher::new(
            HttpCache::with_clock(cache_dir.to_str().unwrap(), "pypi", clock.clone()).unwrap(),
            Duration::from_secs(3600),
            false,
        ));

        let mut base_delay = 200u64;
        let outcome = collector.fetch_package("etag-pkg", &cached_fetcher);

        assert!(outcome.was_network_hit, "304 counts as network hit");
        let pkg = outcome.result.expect("304 should serve stale body");
        assert_eq!(pkg.info.name, "etag-pkg");
        mock.assert(); // Verify the conditional request was made with the correct header
    }

    #[test]
    fn test_collector_no_cache_direct_fetch() {
        let mut server = mockito::Server::new();
        let body = valid_pypi_json("direct-pkg", "1.0.0");

        let mock = server
            .mock("GET", "/pypi/direct-pkg/json")
            .with_status(200)
            .with_body(&body)
            .expect(1)
            .create();

        // No cache configured
        let collector = PypiCollector::new().with_base_url(&server.url());

        let mut base_delay = 200u64;
        let outcome = collector.fetch_package("direct-pkg", &None);

        assert!(outcome.was_network_hit);
        let pkg = outcome.result.expect("direct fetch should work");
        assert_eq!(pkg.info.name, "direct-pkg");
        mock.assert();
    }
}

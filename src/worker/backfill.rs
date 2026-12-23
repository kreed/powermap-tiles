use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use sqlx::PgPool;
use tokio::process::Command;
use tracing::{info, warn};

use super::db;
use super::grids;
use super::replication::{self, Osm2pgsqlConfig};
use crate::history::sync as history_sync;

pub const DEFAULT_OVERPASS_URL: &str = "https://overpass-api.de/api/interpreter";
pub const DEFAULT_OSM_API_URL: &str = "https://api.openstreetmap.org/api/0.6";
pub const DEFAULT_OVERPASS_TIMEOUT_SECS: u32 = 300;
const USER_AGENT: &str = "powermap-worker/backfill (https://ohmsm.org)";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OsmElementKind {
    Node,
    Way,
    Relation,
}

impl OsmElementKind {
    pub fn api_segment(self) -> &'static str {
        match self {
            Self::Node => "node",
            Self::Way => "way",
            Self::Relation => "relation",
        }
    }

    pub fn supports_full(self) -> bool {
        matches!(self, Self::Way | Self::Relation)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct OsmRef {
    pub kind: OsmElementKind,
    pub id: i64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Bbox {
    pub south: f64,
    pub west: f64,
    pub north: f64,
    pub east: f64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct OscSummary {
    pub nodes: usize,
    pub ways: usize,
    pub relations: usize,
}

impl OscSummary {
    pub fn total(self) -> usize {
        self.nodes + self.ways + self.relations
    }
}

#[derive(Debug, Clone)]
pub struct BackfillOpts {
    pub tags: Vec<String>,
    pub overpass: Option<String>,
    pub ids: Vec<String>,
    pub file: Option<PathBuf>,
    pub bbox: Option<String>,
    pub exact_tags: bool,
    pub overpass_url: String,
    pub overpass_timeout_secs: u32,
    pub osm_api_url: String,
    pub work_dir: PathBuf,
    pub keep_osc: Option<PathBuf>,
    pub dry_run: bool,
    pub refresh_lowzoom: bool,
    pub sync_history: bool,
    pub compute_grids: bool,
    pub min_flatnodes_free_mb: u64,
    pub min_scratch_free_mb: u64,
    pub osm_cfg: Osm2pgsqlConfig,
}

pub fn parse_bbox(raw: &str) -> Result<Bbox> {
    let parts: Vec<&str> = raw.split(',').map(str::trim).collect();
    if parts.len() != 4 {
        bail!("--bbox must be 'south,west,north,east', got {raw:?}");
    }
    let south: f64 = parts[0].parse().context("invalid bbox south latitude")?;
    let west: f64 = parts[1].parse().context("invalid bbox west longitude")?;
    let north: f64 = parts[2].parse().context("invalid bbox north latitude")?;
    let east: f64 = parts[3].parse().context("invalid bbox east longitude")?;
    if !(-90.0..=90.0).contains(&south)
        || !(-90.0..=90.0).contains(&north)
        || !(-180.0..=180.0).contains(&west)
        || !(-180.0..=180.0).contains(&east)
        || south >= north
        || west >= east
    {
        bail!("invalid bbox bounds: south={south}, west={west}, north={north}, east={east}");
    }
    Ok(Bbox {
        south,
        west,
        north,
        east,
    })
}

/// Parse OSM object references such as `n123`, `w456`, `r789`, `node/123`, `way/456`, `relation/789`.
pub fn parse_osm_ids(inputs: &[String]) -> Result<Vec<OsmRef>> {
    let mut out = Vec::new();
    for raw in inputs {
        for token in raw.split(',').map(str::trim).filter(|t| !t.is_empty()) {
            let (kind, num_str) = if let Some(rest) = token.strip_prefix("node/") {
                (OsmElementKind::Node, rest)
            } else if let Some(rest) = token.strip_prefix("way/") {
                (OsmElementKind::Way, rest)
            } else if let Some(rest) = token.strip_prefix("relation/") {
                (OsmElementKind::Relation, rest)
            } else if let Some(rest) = token.strip_prefix("rel/") {
                (OsmElementKind::Relation, rest)
            } else if let Some(rest) = token.strip_prefix(['n', 'N']) {
                (OsmElementKind::Node, rest)
            } else if let Some(rest) = token.strip_prefix(['w', 'W']) {
                (OsmElementKind::Way, rest)
            } else if let Some(rest) = token.strip_prefix(['r', 'R']) {
                (OsmElementKind::Relation, rest)
            } else {
                bail!("invalid OSM ID {token:?} (expected e.g. n123, w456, r789, or way/456)");
            };
            let id: i64 = num_str
                .parse()
                .with_context(|| format!("invalid numeric OSM ID in {token:?}"))?;
            if id <= 0 {
                bail!("OSM ID must be positive in {token:?}");
            }
            let r = OsmRef { kind, id };
            if !out.contains(&r) {
                out.push(r);
            }
        }
    }
    Ok(out)
}

fn escape_overpass_str(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

/// Build an Overpass QL query from repeatable `--tag key[=value]` expressions.
/// When `key == "power"` and `!exact_tags`, also includes OSM lifecycle forms
/// (`construction:power`, `disused:power`, `power=construction`+`construction`, `power=disused`+`disused`).
pub fn build_overpass_query_from_tags(
    tags: &[String],
    bbox: Option<Bbox>,
    timeout_secs: u32,
    exact_tags: bool,
) -> Result<String> {
    if tags.is_empty() {
        bail!("at least one --tag expression is required");
    }
    let mut clauses = Vec::new();
    for raw in tags {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            bail!("empty --tag expression");
        }
        if let Some((k, v)) = trimmed.split_once('=') {
            let k = k.trim();
            let v = v.trim();
            if k.is_empty() || v.is_empty() {
                bail!("invalid --tag expression {raw:?} (expected key or key=value)");
            }
            let ek = escape_overpass_str(k);
            let ev = escape_overpass_str(v);
            clauses.push(format!("  nwr[\"{ek}\"=\"{ev}\"];"));
            if !exact_tags && k == "power" {
                clauses.push(format!("  nwr[\"construction:power\"=\"{ev}\"];"));
                clauses.push(format!("  nwr[\"disused:power\"=\"{ev}\"];"));
                clauses.push(format!(
                    "  nwr[\"power\"=\"construction\"][\"construction\"=\"{ev}\"];"
                ));
                clauses.push(format!(
                    "  nwr[\"power\"=\"disused\"][\"disused\"=\"{ev}\"];"
                ));
            }
        } else {
            let ek = escape_overpass_str(trimmed);
            clauses.push(format!("  nwr[\"{ek}\"];"));
        }
    }

    let bbox_header = bbox
        .map(|b| format!("[bbox:{},{},{},{}]", b.south, b.west, b.north, b.east))
        .unwrap_or_default();
    Ok(format!(
        "[out:xml][timeout:{timeout_secs}]{bbox_header};\n(\n{}\n);\n(._;>;);\nout meta;\n",
        clauses.join("\n")
    ))
}

/// Normalize a user-supplied `--overpass` string into a full XML Overpass QL query.
/// Full queries starting with `[` are sent as-is; shorthand statements (e.g.
/// `nwr["power"="switchgear"];`) are wrapped in `[out:xml][timeout:...]; (...); (._;>;); out meta;`.
pub fn normalize_overpass_query(
    raw: &str,
    bbox: Option<Bbox>,
    timeout_secs: u32,
) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("--overpass query must not be empty");
    }
    if trimmed.starts_with('[') {
        return Ok(trimmed.to_owned());
    }
    let stmt = if trimmed.ends_with(';') {
        trimmed.to_owned()
    } else {
        format!("{trimmed};")
    };
    let bbox_header = bbox
        .map(|b| format!("[bbox:{},{},{},{}]", b.south, b.west, b.north, b.east))
        .unwrap_or_default();
    Ok(format!(
        "[out:xml][timeout:{timeout_secs}]{bbox_header};\n(\n  {stmt}\n);\n(._;>;);\nout meta;\n"
    ))
}

/// Build `osmium tags-filter` expressions for `--file` + `--tag`.
pub fn build_osmium_tag_filters(tags: &[String], exact_tags: bool) -> Result<Vec<String>> {
    let mut filters = Vec::new();
    for raw in tags {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            bail!("empty --tag expression");
        }
        if let Some((k, v)) = trimmed.split_once('=') {
            let k = k.trim();
            let v = v.trim();
            if k.is_empty() || v.is_empty() {
                bail!("invalid --tag expression {raw:?}");
            }
            filters.push(format!("nwr/{k}={v}"));
            if !exact_tags && k == "power" {
                filters.push(format!("nwr/construction:power={v}"));
                filters.push(format!("nwr/disused:power={v}"));
                filters.push(format!("nwr/construction={v}"));
                filters.push(format!("nwr/disused={v}"));
            }
        } else {
            filters.push(format!("nwr/{trimmed}"));
        }
    }
    Ok(filters)
}

fn is_osc_filename(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    let lower = name.to_ascii_lowercase();
    lower.ends_with(".osc") || lower.ends_with(".osc.gz") || lower.ends_with(".osc.bz2")
}

fn is_plain_xml_filename(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    let lower = name.to_ascii_lowercase();
    lower.ends_with(".osm") || lower.ends_with(".xml")
}

/// Find the end index (inclusive of `>`) of an XML start/self-closing tag starting at `start`,
/// respecting single- and double-quoted attribute values.
fn find_tag_end(bytes: &[u8], start: usize) -> Option<usize> {
    let mut i = start;
    let mut quote: Option<u8> = None;
    while i < bytes.len() {
        let b = bytes[i];
        match quote {
            Some(q) if b == q => quote = None,
            Some(_) => {}
            None if b == b'"' || b == b'\'' => quote = Some(b),
            None if b == b'>' => return Some(i),
            None => {}
        }
        i += 1;
    }
    None
}

fn extract_xml_attr<'a>(tag: &'a str, attr_name: &str) -> Option<&'a str> {
    let bytes = tag.as_bytes();
    let needle = attr_name.as_bytes();
    let mut i = 1; // skip '<'
    while i + needle.len() + 2 < bytes.len() {
        let b = bytes[i];
        if b == b'"' || b == b'\'' {
            // skip quoted attribute value
            let q = b;
            i += 1;
            while i < bytes.len() && bytes[i] != q {
                i += 1;
            }
            i += 1;
            continue;
        }
        let prev_is_ws = i > 0 && bytes[i - 1].is_ascii_whitespace();
        if prev_is_ws && bytes[i..].starts_with(needle) {
            let after = i + needle.len();
            if after < bytes.len() && bytes[after] == b'=' {
                let q_pos = after + 1;
                if q_pos < bytes.len() && (bytes[q_pos] == b'"' || bytes[q_pos] == b'\'') {
                    let q = bytes[q_pos];
                    let val_start = q_pos + 1;
                    let mut val_end = val_start;
                    while val_end < bytes.len() && bytes[val_end] != q {
                        val_end += 1;
                    }
                    if val_end < bytes.len() {
                        return Some(&tag[val_start..val_end]);
                    }
                }
            }
        }
        i += 1;
    }
    None
}

fn ensure_version_attr(elem: &str) -> String {
    let Some(end) = find_tag_end(elem.as_bytes(), 0) else {
        return elem.to_owned();
    };
    let open_tag = &elem[..=end];
    if extract_xml_attr(open_tag, "version").is_some() {
        return elem.to_owned();
    }
    let insert_at = if open_tag.ends_with("/>") {
        end - 1
    } else {
        end
    };
    let mut out = String::with_capacity(elem.len() + 12);
    out.push_str(&elem[..insert_at]);
    out.push_str(" version=\"1\"");
    out.push_str(&elem[insert_at..]);
    out
}

/// Parse one or more OSM XML documents, check for Overpass `<remark>` errors,
/// deduplicate `<node>`, `<way>`, and `<relation>` elements by ID, and emit a
/// canonical `<osmChange version="0.6"><modify>...</modify></osmChange>` document
/// suitable for `osm2pgsql --append --slim`.
pub fn osm_xml_docs_to_modify_osc<W: Write>(docs: &[&str], mut out: W) -> Result<OscSummary> {
    let mut nodes: BTreeMap<i64, String> = BTreeMap::new();
    let mut ways: BTreeMap<i64, String> = BTreeMap::new();
    let mut relations: BTreeMap<i64, String> = BTreeMap::new();

    for doc in docs {
        let bytes = doc.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            let Some(rel_lt) = bytes[i..].iter().position(|&b| b == b'<') else {
                break;
            };
            let start = i + rel_lt;
            let rest = &doc[start..];

            if rest.starts_with("<!--") {
                if let Some(end_rel) = rest.find("-->") {
                    i = start + end_rel + 3;
                    continue;
                }
                break;
            }

            if rest.starts_with("<remark")
                && rest
                    .as_bytes()
                    .get(7)
                    .is_some_and(|b| b.is_ascii_whitespace() || *b == b'>')
                && let Some(tag_end) = find_tag_end(bytes, start)
                && let Some(close_rel) = doc[tag_end + 1..].find("</remark>")
            {
                let remark = doc[tag_end + 1..tag_end + 1 + close_rel].trim();
                let lower = remark.to_ascii_lowercase();
                if lower.contains("error") || lower.contains("timed out") {
                    bail!("Overpass API returned error remark: {remark}");
                }
                i = tag_end + 1 + close_rel + "</remark>".len();
                continue;
            }

            let elem_spec: Option<(OsmElementKind, &str, &str)> = if rest.starts_with("<node")
                && rest.as_bytes().get(5).is_some_and(u8::is_ascii_whitespace)
            {
                Some((OsmElementKind::Node, "node", "</node>"))
            } else if rest.starts_with("<way")
                && rest.as_bytes().get(4).is_some_and(u8::is_ascii_whitespace)
            {
                Some((OsmElementKind::Way, "way", "</way>"))
            } else if rest.starts_with("<relation")
                && rest.as_bytes().get(9).is_some_and(u8::is_ascii_whitespace)
            {
                Some((OsmElementKind::Relation, "relation", "</relation>"))
            } else {
                None
            };

            if let Some((kind, name, close_tag)) = elem_spec {
                let Some(open_end) = find_tag_end(bytes, start) else {
                    bail!("unterminated <{name}> start tag in OSM XML");
                };
                let open_tag = &doc[start..=open_end];
                let id_str = extract_xml_attr(open_tag, "id")
                    .with_context(|| format!("missing id attribute on <{name}> element"))?;
                let id: i64 = id_str
                    .parse()
                    .with_context(|| format!("invalid id={id_str:?} on <{name}> element"))?;

                let elem_end = if open_tag.ends_with("/>") {
                    open_end + 1
                } else {
                    let Some(close_rel) = doc[open_end + 1..].find(close_tag) else {
                        bail!("unterminated <{name} id=\"{id}\"> element in OSM XML");
                    };
                    open_end + 1 + close_rel + close_tag.len()
                };

                let normalized = ensure_version_attr(&doc[start..elem_end]);
                match kind {
                    OsmElementKind::Node => {
                        nodes.insert(id, normalized);
                    }
                    OsmElementKind::Way => {
                        ways.insert(id, normalized);
                    }
                    OsmElementKind::Relation => {
                        relations.insert(id, normalized);
                    }
                }
                i = elem_end;
                continue;
            }

            i = start + 1;
        }
    }

    writeln!(out, "<?xml version=\"1.0\" encoding=\"UTF-8\"?>")?;
    writeln!(
        out,
        "<osmChange version=\"0.6\" generator=\"powermap-worker\">"
    )?;
    writeln!(out, "<modify>")?;
    for elem in nodes.values() {
        writeln!(out, "  {elem}")?;
    }
    for elem in ways.values() {
        writeln!(out, "  {elem}")?;
    }
    for elem in relations.values() {
        writeln!(out, "  {elem}")?;
    }
    writeln!(out, "</modify>")?;
    writeln!(out, "</osmChange>")?;

    Ok(OscSummary {
        nodes: nodes.len(),
        ways: ways.len(),
        relations: relations.len(),
    })
}

async fn fetch_overpass_xml(overpass_url: &str, query: &str, timeout_secs: u32) -> Result<String> {
    info!(%overpass_url, timeout_secs, "querying Overpass API");
    let max_time = (timeout_secs + 60).to_string();
    let output = Command::new("curl")
        .args([
            "-fsSL",
            "--retry",
            "3",
            "--retry-delay",
            "5",
            "--max-time",
            &max_time,
            "-A",
            USER_AGENT,
            "--data-urlencode",
            &format!("data={query}"),
            overpass_url,
        ])
        .output()
        .await
        .context("failed to spawn curl for Overpass query")?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!(
            "Overpass query failed with {}: {}",
            output.status,
            stderr.trim()
        );
    }
    String::from_utf8(output.stdout).context("Overpass API returned non-UTF-8 response")
}

async fn fetch_osm_api_ids(api_url: &str, refs: &[OsmRef]) -> Result<Vec<String>> {
    let base = api_url.trim_end_matches('/');
    let mut docs = Vec::with_capacity(refs.len());
    for r in refs {
        let url = if r.kind.supports_full() {
            format!("{base}/{}/{}/full", r.kind.api_segment(), r.id)
        } else {
            format!("{base}/{}/{}", r.kind.api_segment(), r.id)
        };
        info!(%url, "fetching OSM object");
        let output = Command::new("curl")
            .args([
                "-fsSL",
                "--retry",
                "3",
                "--retry-delay",
                "3",
                "--max-time",
                "60",
                "-A",
                USER_AGENT,
                &url,
            ])
            .output()
            .await
            .with_context(|| format!("failed to spawn curl for {url}"))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            bail!(
                "OSM API fetch {url} failed with {}: {}",
                output.status,
                stderr.trim()
            );
        }
        docs.push(
            String::from_utf8(output.stdout)
                .with_context(|| format!("OSM API {url} returned non-UTF-8 XML"))?,
        );
    }
    Ok(docs)
}

async fn read_or_filter_local_osm_xml(
    file: &Path,
    tags: &[String],
    exact_tags: bool,
) -> Result<String> {
    if tags.is_empty() && is_plain_xml_filename(file) {
        return tokio::fs::read_to_string(file)
            .await
            .with_context(|| format!("failed to read {}", file.display()));
    }

    let output = if tags.is_empty() {
        info!(file = %file.display(), "converting local OSM file to XML via osmium cat");
        Command::new("osmium")
            .args(["cat", "--no-progress", "-f", "osm", "-o", "-"])
            .arg(file)
            .output()
            .await
            .context("failed to spawn osmium cat")?
    } else {
        let filters = build_osmium_tag_filters(tags, exact_tags)?;
        info!(
            file = %file.display(),
            filters = ?filters,
            "filtering local OSM file via osmium tags-filter"
        );
        Command::new("osmium")
            .args(["tags-filter", "--no-progress", "-f", "osm", "-o", "-"])
            .arg(file)
            .args(&filters)
            .output()
            .await
            .context("failed to spawn osmium tags-filter")?
    };

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!(
            "osmium failed on {} with {}: {}",
            file.display(),
            output.status,
            stderr.trim()
        );
    }
    String::from_utf8(output.stdout).context("osmium produced non-UTF-8 XML")
}

fn validate_source_selection(opts: &BackfillOpts) -> Result<()> {
    let has_file = opts.file.is_some();
    let has_overpass = opts.overpass.is_some();
    let has_ids = !opts.ids.is_empty();
    let has_tags = !opts.tags.is_empty();

    let primary_sources = usize::from(has_file) + usize::from(has_overpass) + usize::from(has_ids);
    if primary_sources > 1 {
        bail!("specify at most one of --file, --overpass, or --ids");
    }
    if primary_sources == 0 && !has_tags {
        bail!("specify an input source: --tag, --overpass, --ids, or --file");
    }
    if has_tags && (has_overpass || has_ids) {
        bail!("--tag cannot be combined with --overpass or --ids (only with --file or Overpass)");
    }
    if opts.bbox.is_some() && (has_file || has_ids) {
        bail!("--bbox is only supported with Overpass queries (--tag or --overpass)");
    }
    Ok(())
}

pub async fn run_backfill(pool: Option<&PgPool>, opts: &BackfillOpts) -> Result<OscSummary> {
    validate_source_selection(opts)?;
    let started = Instant::now();
    let bbox = opts.bbox.as_deref().map(parse_bbox).transpose()?;

    // Direct .osc pass-through when --file is already an osmChange file with no --tag filter.
    let (osc_path, cleanup_osc, summary) = if let Some(file) = &opts.file
        && opts.tags.is_empty()
        && is_osc_filename(file)
    {
        info!(osc = %file.display(), "using existing .osc changefile directly");
        (file.clone(), false, OscSummary::default())
    } else {
        let docs: Vec<String> = if let Some(file) = &opts.file {
            vec![read_or_filter_local_osm_xml(file, &opts.tags, opts.exact_tags).await?]
        } else if !opts.ids.is_empty() {
            let refs = parse_osm_ids(&opts.ids)?;
            fetch_osm_api_ids(&opts.osm_api_url, &refs).await?
        } else {
            let query = if let Some(raw) = &opts.overpass {
                normalize_overpass_query(raw, bbox, opts.overpass_timeout_secs)?
            } else {
                build_overpass_query_from_tags(
                    &opts.tags,
                    bbox,
                    opts.overpass_timeout_secs,
                    opts.exact_tags,
                )?
            };
            vec![fetch_overpass_xml(&opts.overpass_url, &query, opts.overpass_timeout_secs).await?]
        };

        let (dest, should_cleanup) = match &opts.keep_osc {
            Some(path) => {
                if let Some(parent) = path.parent()
                    && !parent.as_os_str().is_empty()
                {
                    tokio::fs::create_dir_all(parent).await?;
                }
                (path.clone(), false)
            }
            None => {
                tokio::fs::create_dir_all(&opts.work_dir).await?;
                let nonce = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_millis();
                let pid = std::process::id();
                (
                    opts.work_dir.join(format!("backfill-{pid}-{nonce}.osc")),
                    true,
                )
            }
        };

        let dest_for_write = dest.clone();
        let summary = tokio::task::spawn_blocking(move || -> Result<OscSummary> {
            let doc_refs: Vec<&str> = docs.iter().map(String::as_str).collect();
            let file = std::fs::File::create(&dest_for_write)
                .with_context(|| format!("failed to create {}", dest_for_write.display()))?;
            let mut writer = std::io::BufWriter::new(file);
            let s = osm_xml_docs_to_modify_osc(&doc_refs, &mut writer)?;
            writer.flush()?;
            Ok(s)
        })
        .await
        .context("XML-to-OSC conversion task panicked")??;

        let size_bytes = tokio::fs::metadata(&dest)
            .await
            .map(|m| m.len())
            .unwrap_or(0);
        info!(
            osc = %dest.display(),
            nodes = summary.nodes,
            ways = summary.ways,
            relations = summary.relations,
            size_kb = size_bytes / 1024,
            "built osmChange <modify> file for backfill"
        );
        (dest, should_cleanup, summary)
    };

    if opts.dry_run {
        info!(
            nodes = summary.nodes,
            ways = summary.ways,
            relations = summary.relations,
            osc = %osc_path.display(),
            "dry-run complete; skipping osm2pgsql --append"
        );
        if cleanup_osc {
            let _ = tokio::fs::remove_file(&osc_path).await;
        }
        return Ok(summary);
    }

    if summary.total() == 0 && !opts.file.as_deref().is_some_and(is_osc_filename) {
        warn!("backfill query matched 0 OSM elements; nothing to append");
        if cleanup_osc {
            let _ = tokio::fs::remove_file(&osc_path).await;
        }
        return Ok(summary);
    }

    if let Some(flatnodes) = opts.osm_cfg.flatnodes_path.as_deref() {
        replication::ensure_disk_headroom("flatnodes", flatnodes, opts.min_flatnodes_free_mb)?;
    }
    let scratch_dir = std::env::var_os("TMPDIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| opts.work_dir.clone());
    replication::ensure_disk_headroom("scratch", &scratch_dir, opts.min_scratch_free_mb)?;

    let pool = pool.context("--database-url / DATABASE_URL is required unless --dry-run is set")?;
    let lock_conn = replication::acquire_osm2pgsql_lock(pool).await?;
    let append_res = replication::run_append(&opts.osm_cfg, &osc_path).await;
    replication::release_osm2pgsql_lock(lock_conn).await;

    if cleanup_osc {
        let _ = tokio::fs::remove_file(&osc_path).await;
    }
    append_res?;

    if opts.sync_history {
        history_sync::ensure_sync_indexes(pool).await?;
        let sync_summary =
            history_sync::drain_outbox(pool, history_sync::DEFAULT_SYNC_BATCH_SIZE).await?;
        info!(
            lines = sync_summary.lines_updated,
            points = sync_summary.points_updated,
            polygons = sync_summary.polygons_updated,
            "drained history outbox after backfill"
        );
    }

    if opts.compute_grids {
        let grid_summary = grids::compute_and_store_grids(pool).await?;
        info!(
            grids = grid_summary.grids,
            members = grid_summary.members,
            collisions = grid_summary.collisions,
            elapsed_ms = grid_summary.elapsed_ms,
            "recomputed grids after backfill"
        );
    }

    if opts.refresh_lowzoom {
        db::refresh_lowzoom(pool).await?;
        info!("refreshed power_line_lowzoom after backfill");
    }

    info!(
        elapsed_ms = started.elapsed().as_millis(),
        nodes = summary.nodes,
        ways = summary.ways,
        relations = summary.relations,
        "backfill complete"
    );
    Ok(summary)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_overpass_query_for_power_tags_with_lifecycle_expansion() {
        let q = build_overpass_query_from_tags(
            &["power=switchgear".into(), "compensator".into()],
            Some(Bbox {
                south: 45.0,
                west: -75.0,
                north: 46.0,
                east: -73.0,
            }),
            180,
            false,
        )
        .unwrap();
        assert!(q.starts_with("[out:xml][timeout:180][bbox:45,-75,46,-73];"));
        assert!(q.contains("nwr[\"power\"=\"switchgear\"];"));
        assert!(q.contains("nwr[\"construction:power\"=\"switchgear\"];"));
        assert!(q.contains("nwr[\"disused:power\"=\"switchgear\"];"));
        assert!(q.contains("nwr[\"power\"=\"construction\"][\"construction\"=\"switchgear\"];"));
        assert!(q.contains("nwr[\"compensator\"];"));
        assert!(q.contains("(._;>;);\nout meta;"));

        let exact =
            build_overpass_query_from_tags(&["power=switchgear".into()], None, 300, true).unwrap();
        assert!(exact.contains("nwr[\"power\"=\"switchgear\"];"));
        assert!(!exact.contains("construction:power"));
    }

    #[test]
    fn normalizes_shorthand_and_full_overpass_queries() {
        let short = normalize_overpass_query("nwr[\"power\"=\"compensator\"]", None, 120).unwrap();
        assert!(short.starts_with("[out:xml][timeout:120];"));
        assert!(short.contains("nwr[\"power\"=\"compensator\"];"));
        assert!(short.contains("out meta;"));

        let full = "[out:xml][timeout:60];node(1);out meta;";
        assert_eq!(normalize_overpass_query(full, None, 120).unwrap(), full);
    }

    #[test]
    fn parses_osm_ids_and_bboxes() {
        let refs = parse_osm_ids(&[
            "n123, w456, r789".into(),
            "node/123".into(),
            "way/999".into(),
            "relation/42".into(),
        ])
        .unwrap();
        assert_eq!(
            refs,
            vec![
                OsmRef {
                    kind: OsmElementKind::Node,
                    id: 123
                },
                OsmRef {
                    kind: OsmElementKind::Way,
                    id: 456
                },
                OsmRef {
                    kind: OsmElementKind::Relation,
                    id: 789
                },
                OsmRef {
                    kind: OsmElementKind::Way,
                    id: 999
                },
                OsmRef {
                    kind: OsmElementKind::Relation,
                    id: 42
                },
            ]
        );
        assert!(parse_osm_ids(&["x123".into()]).is_err());
        assert!(parse_osm_ids(&["w0".into()]).is_err());

        let bb = parse_bbox("31.0, -96.0, 32.5, -94.0").unwrap();
        assert_eq!(bb.south, 31.0);
        assert_eq!(bb.east, -94.0);
        assert!(parse_bbox("32.5,-96.0,31.0,-94.0").is_err());
    }

    #[test]
    fn converts_and_deduplicates_osm_xml_into_canonical_modify_osc() {
        let doc_a = r#"<?xml version="1.0" encoding="UTF-8"?>
<osm version="0.6">
  <way id="200" version="2">
    <nd ref="20"/>
    <nd ref="10"/>
    <tag k="power" v="switchgear"/>
  </way>
  <node id="20" lat="49.6" lon="6.1"/>
  <node id="10" lat="49.5" lon="6.0" version="3">
    <tag k="power" v="compensator"/>
    <tag k="note" v="a > b"/>
  </node>
</osm>"#;
        let doc_b = r#"<osm version="0.6">
  <node id="10" lat="49.5" lon="6.0" version="4">
    <tag k="power" v="compensator"/>
    <tag k="compensator" v="statcom"/>
  </node>
  <relation id="300" version="1">
    <member type="way" ref="200" role="outer"/>
    <tag k="type" v="multipolygon"/>
  </relation>
</osm>"#;

        let mut buf = Vec::new();
        let summary = osm_xml_docs_to_modify_osc(&[doc_a, doc_b], &mut buf).unwrap();
        assert_eq!(
            summary,
            OscSummary {
                nodes: 2,
                ways: 1,
                relations: 1
            }
        );

        let osc = String::from_utf8(buf).unwrap();
        assert!(osc.contains("<osmChange version=\"0.6\""));
        assert!(osc.contains("<modify>"));
        assert!(osc.contains("compensator\" v=\"statcom\""));
        // Missing version on node 20 gets version="1"
        assert!(osc.contains("<node id=\"20\" lat=\"49.6\" lon=\"6.1\" version=\"1\"/>"));
        // Canonical ordering: node 10 < node 20 < way 200 < relation 300
        let pos_n10 = osc.find("<node id=\"10\"").unwrap();
        let pos_n20 = osc.find("<node id=\"20\"").unwrap();
        let pos_w200 = osc.find("<way id=\"200\"").unwrap();
        let pos_r300 = osc.find("<relation id=\"300\"").unwrap();
        assert!(pos_n10 < pos_n20 && pos_n20 < pos_w200 && pos_w200 < pos_r300);
    }

    #[test]
    fn rejects_overpass_error_remarks() {
        let xml = r#"<osm version="0.6">
  <remark> runtime error: Query timed out in "recurse" at line 5 after 180 seconds. </remark>
</osm>"#;
        let mut buf = Vec::new();
        let err = osm_xml_docs_to_modify_osc(&[xml], &mut buf).unwrap_err();
        assert!(
            err.to_string()
                .contains("Overpass API returned error remark")
        );
    }
}

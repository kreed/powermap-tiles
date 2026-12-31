use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use sqlx::PgPool;
use tokio::process::Command;
use tracing::{info, warn};

use super::replication::{self, Osm2pgsqlConfig};

pub const DEFAULT_OVERPASS_URL: &str = "https://overpass-api.de/api/interpreter";
pub const DEFAULT_OVERPASS_TIMEOUT_SECS: u32 = 300;
const USER_AGENT: &str = "powermap-worker/backfill (https://ohmsm.org)";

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
    pub file: Option<PathBuf>,
    pub bbox: Option<String>,
    pub exact_tags: bool,
    pub overpass_url: String,
    pub overpass_timeout_secs: u32,
    pub work_dir: PathBuf,
    pub dry_run: bool,
    pub min_flatnodes_free_mb: u64,
    pub min_scratch_free_mb: u64,
    pub osm_cfg: Osm2pgsqlConfig,
}

fn format_bbox_header(raw: Option<&str>) -> Result<String> {
    let Some(raw) = raw else {
        return Ok(String::new());
    };
    let parts: Vec<f64> = raw
        .split(',')
        .map(|s| s.trim().parse::<f64>())
        .collect::<std::result::Result<_, _>>()
        .with_context(|| format!("--bbox must be 'south,west,north,east', got {raw:?}"))?;
    let [s, w, n, e] = parts.as_slice() else {
        bail!("--bbox must have 4 comma-separated numbers, got {raw:?}");
    };
    if !(-90.0..=90.0).contains(s)
        || !(-90.0..=90.0).contains(n)
        || !(-180.0..=180.0).contains(w)
        || !(-180.0..=180.0).contains(e)
        || s >= n
        || w >= e
    {
        bail!("invalid --bbox bounds: {raw:?}");
    }
    Ok(format!("[bbox:{s},{w},{n},{e}]"))
}

fn parse_tag_expr(raw: &str) -> Result<(&str, Option<&str>)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("empty --tag expression");
    }
    if let Some((k, v)) = trimmed.split_once('=') {
        let (k, v) = (k.trim(), v.trim());
        if k.is_empty() || v.is_empty() {
            bail!("invalid --tag expression {raw:?} (expected key or key=value)");
        }
        Ok((k, Some(v)))
    } else {
        Ok((trimmed, None))
    }
}

/// Build an Overpass QL query from `--tag` expressions, expanding OSM `power`
/// lifecycle forms (`construction:power`, `disused:power`, etc.) unless `exact_tags` is set.
pub fn build_overpass_query_from_tags(
    tags: &[String],
    bbox: Option<&str>,
    timeout_secs: u32,
    exact_tags: bool,
) -> Result<String> {
    let esc = |s: &str| s.replace('\\', "\\\\").replace('"', "\\\"");
    let mut clauses = Vec::new();
    for raw in tags {
        match parse_tag_expr(raw)? {
            (k, Some(v)) => {
                let (ek, ev) = (esc(k), esc(v));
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
            }
            (k, None) => clauses.push(format!("  nwr[\"{}\"];", esc(k))),
        }
    }
    let bbox_header = format_bbox_header(bbox)?;
    Ok(format!(
        "[out:xml][timeout:{timeout_secs}]{bbox_header};\n(\n{}\n);\n(._;>;);\nout meta;\n",
        clauses.join("\n")
    ))
}

/// Normalize a `--overpass` query: full queries starting with `[` are sent verbatim;
/// shorthand statements (e.g. `nwr["power"="switchgear"];`) are wrapped automatically.
pub fn normalize_overpass_query(
    raw: &str,
    bbox: Option<&str>,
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
    let bbox_header = format_bbox_header(bbox)?;
    Ok(format!(
        "[out:xml][timeout:{timeout_secs}]{bbox_header};\n(\n  {stmt}\n);\n(._;>;);\nout meta;\n"
    ))
}

/// Build `osmium tags-filter` arguments matching [`build_overpass_query_from_tags`].
///
/// When lifecycle expansion is active (`power=<v>` without `exact_tags`), Stage 1
/// scopes the input down to matching `power` tags plus `nwr/power={construction,disused}`,
/// and an optional Stage 2 narrows those lifecycle objects to `construction=<v>` /
/// `disused=<v>` so non-power `highway=construction` / `railway=disused` elements are
/// never pulled into backfill.
fn build_osmium_tag_filter_stages(
    tags: &[String],
    exact_tags: bool,
) -> Result<(Vec<String>, Option<Vec<String>>)> {
    let mut pre = Vec::new();
    let mut post = Vec::new();
    let mut has_lifecycle_power = false;

    for raw in tags {
        match parse_tag_expr(raw)? {
            (k, Some(v)) => {
                let expr = format!("nwr/{k}={v}");
                pre.push(expr.clone());
                post.push(expr);
                if !exact_tags && k == "power" {
                    has_lifecycle_power = true;
                    let cp = format!("nwr/construction:power={v}");
                    let dp = format!("nwr/disused:power={v}");
                    pre.push(cp.clone());
                    pre.push(dp.clone());
                    post.push(cp);
                    post.push(dp);
                    post.push(format!("nwr/construction={v}"));
                    post.push(format!("nwr/disused={v}"));
                }
            }
            (k, None) => {
                let expr = format!("nwr/{k}");
                pre.push(expr.clone());
                post.push(expr);
            }
        }
    }

    if has_lifecycle_power {
        pre.push("nwr/power=construction".to_owned());
        pre.push("nwr/power=disused".to_owned());
        Ok((pre, Some(post)))
    } else {
        Ok((pre, None))
    }
}

fn is_osc_filename(path: &Path) -> bool {
    path.file_name().and_then(|n| n.to_str()).is_some_and(|n| {
        let l = n.to_ascii_lowercase();
        l.ends_with(".osc") || l.ends_with(".osc.gz") || l.ends_with(".osc.bz2")
    })
}

fn find_tag_end(bytes: &[u8], start: usize) -> Option<usize> {
    let mut quote: Option<u8> = None;
    for (i, &b) in bytes.iter().enumerate().skip(start) {
        match quote {
            Some(q) if b == q => quote = None,
            Some(_) => {}
            None if b == b'"' || b == b'\'' => quote = Some(b),
            None if b == b'>' => return Some(i),
            None => {}
        }
    }
    None
}

/// Stream `<node>`, `<way>`, and `<relation>` elements from an OSM XML document
/// into `<osmChange version="0.6"><modify>...</modify></osmChange>` for `osm2pgsql --append`,
/// failing closed on Overpass `<remark>` runtime errors.
pub fn osm_xml_to_modify_osc<W: Write>(doc: &str, mut out: W) -> Result<OscSummary> {
    writeln!(out, "<?xml version=\"1.0\" encoding=\"UTF-8\"?>")?;
    writeln!(
        out,
        "<osmChange version=\"0.6\" generator=\"powermap-worker\">"
    )?;
    writeln!(out, "<modify>")?;

    let bytes = doc.as_bytes();
    let mut summary = OscSummary::default();
    let mut i = 0;

    while let Some(rel_lt) = bytes[i..].iter().position(|&b| b == b'<') {
        let start = i + rel_lt;
        let rest = &doc[start..];

        if rest.starts_with("<!--") {
            let Some(end_rel) = rest.find("-->") else {
                break;
            };
            i = start + end_rel + 3;
            continue;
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

        let elem = if rest.starts_with("<node")
            && rest.as_bytes().get(5).is_some_and(u8::is_ascii_whitespace)
        {
            Some(("node", "</node>", &mut summary.nodes))
        } else if rest.starts_with("<way")
            && rest.as_bytes().get(4).is_some_and(u8::is_ascii_whitespace)
        {
            Some(("way", "</way>", &mut summary.ways))
        } else if rest.starts_with("<relation")
            && rest.as_bytes().get(9).is_some_and(u8::is_ascii_whitespace)
        {
            Some(("relation", "</relation>", &mut summary.relations))
        } else {
            None
        };

        if let Some((name, close_tag, counter)) = elem {
            let open_end = find_tag_end(bytes, start)
                .with_context(|| format!("unterminated <{name}> start tag in OSM XML"))?;
            let elem_end = if doc[start..=open_end].ends_with("/>") {
                open_end + 1
            } else {
                let close_rel = doc[open_end + 1..]
                    .find(close_tag)
                    .with_context(|| format!("unterminated <{name}> element in OSM XML"))?;
                open_end + 1 + close_rel + close_tag.len()
            };
            writeln!(out, "  {}", &doc[start..elem_end])?;
            *counter += 1;
            i = elem_end;
            continue;
        }

        i = start + 1;
    }

    writeln!(out, "</modify>")?;
    writeln!(out, "</osmChange>")?;
    Ok(summary)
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
        bail!(
            "Overpass query failed with {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    String::from_utf8(output.stdout).context("Overpass API returned non-UTF-8 response")
}

async fn read_local_osm_xml(file: &Path, tags: &[String], exact_tags: bool) -> Result<String> {
    let is_plain_xml = file.file_name().and_then(|n| n.to_str()).is_some_and(|n| {
        let l = n.to_ascii_lowercase();
        l.ends_with(".osm") || l.ends_with(".xml")
    });
    if tags.is_empty() && is_plain_xml {
        return tokio::fs::read_to_string(file)
            .await
            .with_context(|| format!("failed to read {}", file.display()));
    }

    let mut cmd = Command::new("osmium");
    if tags.is_empty() {
        info!(file = %file.display(), "converting local OSM file to XML via osmium cat");
        cmd.args(["cat", "--no-progress", "-f", "osm", "-o", "-"])
            .arg(file);
    } else {
        let (pre_filters, post_filters) = build_osmium_tag_filter_stages(tags, exact_tags)?;
        if let Some(post_filters) = post_filters {
            info!(
                file = %file.display(),
                ?pre_filters,
                ?post_filters,
                "filtering local OSM file via two-stage osmium tags-filter"
            );
            let mut child1 = Command::new("osmium")
                .args(["tags-filter", "--no-progress", "-f", "pbf", "-o", "-"])
                .arg(file)
                .args(&pre_filters)
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .context("failed to spawn stage-1 osmium")?;
            let stage1_stdout: Stdio = child1
                .stdout
                .take()
                .context("missing stage-1 osmium stdout")?
                .try_into()
                .context("converting stage-1 osmium stdout pipe")?;
            let child2 = Command::new("osmium")
                .args([
                    "tags-filter",
                    "--no-progress",
                    "-F",
                    "pbf",
                    "-f",
                    "osm",
                    "-o",
                    "-",
                    "-",
                ])
                .args(&post_filters)
                .stdin(stage1_stdout)
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .context("failed to spawn stage-2 osmium")?;
            let (out1, out2) =
                tokio::try_join!(child1.wait_with_output(), child2.wait_with_output())
                    .context("waiting for two-stage osmium filter")?;
            if !out1.status.success() {
                bail!(
                    "osmium stage-1 failed on {} with {}: {}",
                    file.display(),
                    out1.status,
                    String::from_utf8_lossy(&out1.stderr).trim()
                );
            }
            if !out2.status.success() {
                bail!(
                    "osmium stage-2 failed on {} with {}: {}",
                    file.display(),
                    out2.status,
                    String::from_utf8_lossy(&out2.stderr).trim()
                );
            }
            return String::from_utf8(out2.stdout).context("osmium produced non-UTF-8 XML");
        }
        info!(file = %file.display(), ?pre_filters, "filtering local OSM file via osmium tags-filter");
        cmd.args(["tags-filter", "--no-progress", "-f", "osm", "-o", "-"])
            .arg(file)
            .args(&pre_filters);
    }
    let output = cmd.output().await.context("failed to spawn osmium")?;
    if !output.status.success() {
        bail!(
            "osmium failed on {} with {}: {}",
            file.display(),
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    String::from_utf8(output.stdout).context("osmium produced non-UTF-8 XML")
}

pub async fn run_backfill(pool: Option<&PgPool>, opts: &BackfillOpts) -> Result<OscSummary> {
    if opts.file.is_some() && opts.overpass.is_some() {
        bail!("specify at most one of --file or --overpass");
    }
    if opts.file.is_none() && opts.overpass.is_none() && opts.tags.is_empty() {
        bail!("specify an input source: --tag, --overpass, or --file");
    }
    if !opts.tags.is_empty() && opts.overpass.is_some() {
        bail!("--tag cannot be combined with --overpass");
    }
    if opts.bbox.is_some() && opts.file.is_some() {
        bail!("--bbox is only supported with Overpass queries (--tag or --overpass)");
    }

    let started = Instant::now();
    let (osc_path, used_existing_osc, summary) = if let Some(file) = &opts.file
        && opts.tags.is_empty()
        && is_osc_filename(file)
    {
        info!(osc = %file.display(), "using existing .osc changefile directly");
        (file.clone(), true, OscSummary::default())
    } else {
        let xml = if let Some(file) = &opts.file {
            read_local_osm_xml(file, &opts.tags, opts.exact_tags).await?
        } else {
            let query = match &opts.overpass {
                Some(raw) => {
                    normalize_overpass_query(raw, opts.bbox.as_deref(), opts.overpass_timeout_secs)?
                }
                None => build_overpass_query_from_tags(
                    &opts.tags,
                    opts.bbox.as_deref(),
                    opts.overpass_timeout_secs,
                    opts.exact_tags,
                )?,
            };
            fetch_overpass_xml(&opts.overpass_url, &query, opts.overpass_timeout_secs).await?
        };

        tokio::fs::create_dir_all(&opts.work_dir).await?;
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis();
        let dest = opts
            .work_dir
            .join(format!("backfill-{}-{nonce}.osc", std::process::id()));
        let dest_write = dest.clone();

        let conv_res = tokio::task::spawn_blocking(move || -> Result<OscSummary> {
            let file = std::fs::File::create(&dest_write)
                .with_context(|| format!("failed to create {}", dest_write.display()))?;
            let mut writer = std::io::BufWriter::new(file);
            let s = osm_xml_to_modify_osc(&xml, &mut writer)?;
            writer.flush()?;
            Ok(s)
        })
        .await
        .context("XML-to-OSC conversion task panicked")?;
        let summary = match conv_res {
            Ok(s) => s,
            Err(err) => {
                let _ = tokio::fs::remove_file(&dest).await;
                return Err(err);
            }
        };

        let size_kb = tokio::fs::metadata(&dest)
            .await
            .map(|m| m.len() / 1024)
            .unwrap_or(0);
        info!(
            osc = %dest.display(),
            nodes = summary.nodes,
            ways = summary.ways,
            relations = summary.relations,
            size_kb,
            "built osmChange <modify> file for backfill"
        );
        (dest, false, summary)
    };
    let cleanup_osc = !used_existing_osc;

    if opts.dry_run || (summary.total() == 0 && !used_existing_osc) {
        if opts.dry_run {
            info!(
                nodes = summary.nodes,
                ways = summary.ways,
                relations = summary.relations,
                "dry-run complete; skipping osm2pgsql --append"
            );
        } else {
            warn!("backfill query matched 0 OSM elements; nothing to append");
        }
        if cleanup_osc {
            let _ = tokio::fs::remove_file(&osc_path).await;
        }
        return Ok(summary);
    }

    replication::check_osm2pgsql_disk_headroom(
        opts.osm_cfg.flatnodes_path.as_deref(),
        &opts.work_dir,
        opts.min_flatnodes_free_mb,
        opts.min_scratch_free_mb,
    )?;

    let pool = pool.context("--database-url / DATABASE_URL is required unless --dry-run is set")?;
    let lock_conn = replication::acquire_osm2pgsql_lock(pool).await?;
    let append_res = replication::run_append(&opts.osm_cfg, &osc_path).await;
    replication::release_osm2pgsql_lock(lock_conn).await;

    if cleanup_osc {
        let _ = tokio::fs::remove_file(&osc_path).await;
    }
    append_res?;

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
            Some("45,-75,46,-73"),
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
        assert!(!exact.contains("construction:power"));
        assert!(
            build_overpass_query_from_tags(
                &["power=switchgear".into()],
                Some("46,-75,45,-73"),
                60,
                true
            )
            .is_err()
        );
    }

    #[test]
    fn normalizes_shorthand_and_full_overpass_queries() {
        let short = normalize_overpass_query("nwr[\"power\"=\"compensator\"]", None, 120).unwrap();
        assert!(short.starts_with("[out:xml][timeout:120];"));
        assert!(short.contains("nwr[\"power\"=\"compensator\"];"));

        let full = "[out:xml][timeout:60];node(1);out meta;";
        assert_eq!(normalize_overpass_query(full, None, 120).unwrap(), full);
    }

    #[test]
    fn wraps_osm_xml_into_modify_osc_and_rejects_overpass_remarks() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<osm version="0.6">
  <note>Included data</note>
  <!-- comment with <node id="999"/> -->
  <node id="10" lat="49.5" lon="6.0" version="3">
    <tag k="power" v="compensator"/>
    <tag k="note" v="a > b"/>
  </node>
  <way id="200" version="2">
    <nd ref="10"/>
    <tag k="power" v="switchgear"/>
  </way>
  <relation id="300" version="1">
    <member type="way" ref="200" role="outer"/>
  </relation>
</osm>"#;

        let mut buf = Vec::new();
        let summary = osm_xml_to_modify_osc(xml, &mut buf).unwrap();
        assert_eq!(
            summary,
            OscSummary {
                nodes: 1,
                ways: 1,
                relations: 1
            }
        );
        let osc = String::from_utf8(buf).unwrap();
        assert!(osc.contains("<osmChange version=\"0.6\""));
        assert!(osc.contains("<modify>"));
        assert!(!osc.contains("id=\"999\""));
        assert!(osc.contains("<tag k=\"note\" v=\"a > b\"/>"));

        let err_xml = r#"<osm version="0.6"><remark>runtime error: Query timed out</remark></osm>"#;
        let err = osm_xml_to_modify_osc(err_xml, &mut Vec::new()).unwrap_err();
        assert!(
            err.to_string()
                .contains("Overpass API returned error remark")
        );
    }

    #[test]
    fn osmium_tag_filter_stages_scope_lifecycle_tags_to_power() {
        let (pre, post) = build_osmium_tag_filter_stages(
            &["power=switchgear".into(), "compensator".into()],
            false,
        )
        .unwrap();
        assert!(pre.contains(&"nwr/power=switchgear".to_owned()));
        assert!(pre.contains(&"nwr/construction:power=switchgear".to_owned()));
        assert!(pre.contains(&"nwr/power=construction".to_owned()));
        assert!(pre.contains(&"nwr/power=disused".to_owned()));
        assert!(!pre.contains(&"nwr/construction=switchgear".to_owned()));
        assert!(!pre.contains(&"nwr/disused=switchgear".to_owned()));

        let post = post.expect("lifecycle power tags should use stage-2 filter");
        assert!(post.contains(&"nwr/construction=switchgear".to_owned()));
        assert!(post.contains(&"nwr/disused=switchgear".to_owned()));

        let (exact_pre, exact_post) =
            build_osmium_tag_filter_stages(&["power=switchgear".into()], true).unwrap();
        assert_eq!(exact_pre, vec!["nwr/power=switchgear"]);
        assert!(exact_post.is_none());
    }
}

// Vendored from openai/mcpfs (Apache-2.0), vfs/src/search.rs. See UPSTREAM.md.
// Local changes: the index is built from published entries instead of inodes;
// `--prompts` is an mcpstore extension and the default scope stays upstream's
// three namespaces; matching is split from `run` so it can be tested; one
// row is returned as bytes and the rows are ordered on their own, so the
// Windows entry (`powershell`) writes the same index.

use std::ffi::OsString;
use std::fs::File;
use std::io::{self, BufRead, BufReader, BufWriter, Write};
use std::path::Path;

use serde_json::Value;

use super::catalog_budget::CatalogBudget;
use super::tree::{NAMESPACES, PROMPTS};
use super::{bail, ensure, Result};

const USAGE: &str = "Usage: search [--tools] [--resources] [--skills] [--prompts] [--] QUERY\n\
Search names and descriptions for a case-insensitive literal substring.\n\
Print matching paths relative to the published root.";

/// Searchable merged namespaces; the first three are upstream's and the default.
const SCOPES: [&str; 4] = [NAMESPACES[0], NAMESPACES[1], NAMESPACES[2], PROMPTS];

const ROW: &str = "#[";

/// What the index knows about one entry: upstream's extended attributes.
#[derive(Debug, Default)]
pub(crate) struct SearchEntry<'a> {
    pub name: Option<&'a str>,
    pub description: Option<&'a str>,
    pub uri: Option<&'a str>,
    pub frontmatter: Option<&'a Value>,
}

/// One row of the index: a comment holding the path and its lowercase
/// searchable text.
fn row(path: &str, entry: &SearchEntry<'_>, budget: &CatalogBudget) -> Result<Vec<u8>> {
    let namespace = path.split('/').next().unwrap_or(path);
    let mut name = entry.name;
    let mut description = entry.description;
    let mut displayed = path.rsplit('/').next().unwrap_or(path);
    match namespace {
        "tools" if name.is_none() => return Ok(Vec::new()),
        "resources" => {
            let Some(uri) = entry.uri else {
                return Ok(Vec::new());
            };
            name = name.or(Some(uri));
        }
        "skills" => {
            let Some(skill_root) = entry.uri.and_then(|uri| uri.strip_suffix("/SKILL.md")) else {
                return Ok(Vec::new());
            };
            let skill = entry.frontmatter.unwrap_or(&Value::Null);
            name = skill["name"]
                .as_str()
                .or_else(|| skill_root.rsplit('/').next());
            description = skill["description"].as_str().or(description);
            if let Some((parent, _)) = path.rsplit_once('/') {
                displayed = parent.rsplit('/').next().unwrap_or(parent);
            }
        }
        // mcpstore extension: the prompt name is the file name without `.json`.
        "prompts" => {
            displayed = path
                .strip_suffix(".json")
                .and_then(|stem| stem.rsplit('/').next())
                .unwrap_or(path);
        }
        _ => {}
    }
    let extra = [name.filter(|name| *name != displayed), description];
    // Bound the temporary lowercase strings as well as the serialized index.
    let source_bytes = displayed.len() + extra.iter().flatten().map(|v| v.len()).sum::<usize>();
    ensure!(
        source_bytes <= budget.remaining(),
        "catalog exceeds mount byte limit"
    );
    let mut searchable = displayed.to_lowercase();
    for value in extra.into_iter().flatten() {
        searchable.push('\0');
        searchable.push_str(&value.to_lowercase());
    }
    let mut row = b"#".to_vec();
    serde_json::to_writer(&mut row, &(path, searchable))?;
    row.push(b'\n');
    Ok(row)
}

/// The rows of the merged namespaces: upstream walks them in `NAMESPACES`
/// order, then `prompts`; the order below each namespace stays the caller's.
fn ordered<'a>(
    rows: &'a [(String, SearchEntry<'_>)],
) -> Vec<(usize, &'a str, &'a SearchEntry<'a>)> {
    let mut rows: Vec<_> = rows
        .iter()
        .filter_map(|(path, entry)| {
            let namespace = path.split('/').next()?;
            let scope = SCOPES.iter().position(|name| *name == namespace)?;
            Some((scope, path.as_str(), entry))
        })
        .collect();
    rows.sort_by_key(|(scope, _, _)| *scope);
    rows
}

/// Generate one executable with a catalog snapshot in shell comments after exec.
/// Rows arrive in `Layout::files` order, which is upstream's tree order.
pub(crate) fn script(
    executable: &Path,
    rows: &[(String, SearchEntry<'_>)],
    budget: &CatalogBudget,
) -> Result<Vec<u8>> {
    ensure!(
        super::tool::quoted_len(
            executable.as_os_str().as_encoded_bytes(),
            budget.remaining()
        )
        .is_some(),
        "catalog exceeds mount byte limit"
    );
    let mut header = b"#!/bin/bash\n# Search published MCP names and descriptions. Run with --help for usage.\nexec ".to_vec();
    super::tool::shell_word(&mut header, executable.as_os_str().as_encoded_bytes());
    header.extend_from_slice(b" fs search \"$0\" -- \"$@\"\n\n# Catalog snapshot\n");
    budget.write_bytes(|out| {
        out.write_all(&header)?;
        for (_, path, entry) in ordered(rows) {
            out.write_all(&row(path, entry, budget)?)?;
        }
        Ok(())
    })
}

/// The Windows search entry (mcpstore extension): the same rows, in the same
/// order, after the fixed logic that hands the entry's words to the driver.
pub(crate) fn powershell(
    executable: &Path,
    rows: &[(String, SearchEntry<'_>)],
    budget: &CatalogBudget,
) -> Result<Vec<u8>> {
    let header = super::tool::powershell::search_header(executable);
    budget.charge(header.len())?;
    let mut script = header;
    script.extend(budget.write_bytes(|out| {
        for (_, path, entry) in ordered(rows) {
            let line = String::from_utf8(row(path, entry, budget)?)
                .map_err(|cause| format!("a name or description is not text: {cause}"))?;
            out.write_all(&super::tool::powershell::comment(&line))?;
        }
        Ok(())
    })?);
    Ok(script)
}

/// Print the rows of the enabled scopes whose lowercase index contains the query.
fn matching(
    catalog: &mut impl BufRead,
    scopes: &[bool],
    query: &str,
    out: &mut impl Write,
) -> Result<()> {
    let query = query.to_lowercase();
    let mut line = String::new();
    while catalog.read_line(&mut line)? != 0 {
        if line.starts_with(ROW) {
            let (path, searchable): (String, String) = serde_json::from_str(&line[1..])
                .map_err(|cause| format!("invalid published search catalog: {cause}"))?;
            let namespace = path.split('/').next().unwrap_or_default();
            if SCOPES
                .iter()
                .zip(scopes)
                .any(|(name, enabled)| *name == namespace && *enabled)
                && searchable.contains(&query)
            {
                writeln!(out, "{path}")?;
            }
        }
        line.clear();
    }
    Ok(())
}

pub fn run(script: &Path, args: &[OsString]) -> Result<bool> {
    let mut scopes = [false; SCOPES.len()];
    let mut query = None;
    let mut options = true;
    for arg in args {
        let arg = arg.to_str().ok_or("search arguments must be UTF-8")?;
        if options {
            match arg {
                "-h" | "--help" => {
                    println!("{USAGE}");
                    return Ok(true);
                }
                "--" => {
                    options = false;
                    continue;
                }
                _ => {}
            }
            if let Some(scope) = arg
                .strip_prefix("--")
                .and_then(|flag| SCOPES.iter().position(|name| *name == flag))
            {
                scopes[scope] = true;
                continue;
            }
            if arg.starts_with('-') {
                bail!("unknown search option {arg}\n{USAGE}");
            }
        }
        ensure!(query.replace(arg).is_none(), "{USAGE}");
    }
    let query = query.filter(|query| !query.is_empty()).ok_or(USAGE)?;
    let mut catalog = BufReader::new(
        File::open(script).map_err(|cause| format!("opening published search script: {cause}"))?,
    );
    if !scopes.contains(&true) {
        scopes[..NAMESPACES.len()].fill(true);
    }
    let mut out = BufWriter::new(io::stdout().lock());
    matching(&mut catalog, &scopes, &query, &mut out)?;
    out.flush()?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn index() -> Vec<u8> {
        let rows = [
            (
                "tools/forecast".to_owned(),
                SearchEntry {
                    name: Some("forecast"),
                    description: Some("Weather by City"),
                    ..Default::default()
                },
            ),
            (
                "tools/lookup".to_owned(),
                SearchEntry {
                    name: Some("lookup"),
                    description: None,
                    ..Default::default()
                },
            ),
            (
                "resources/guide/intro".to_owned(),
                SearchEntry {
                    name: None,
                    description: None,
                    uri: Some("docs://guide/intro"),
                    frontmatter: None,
                },
            ),
            (
                "resources/guide.pdf".to_owned(),
                SearchEntry {
                    name: None,
                    description: None,
                    uri: Some("docs://guide.pdf"),
                    frontmatter: None,
                },
            ),
            (
                "resources/weather/today".to_owned(),
                SearchEntry {
                    name: None,
                    description: None,
                    uri: Some("weather://today"),
                    frontmatter: None,
                },
            ),
            (
                "skills/demo/SKILL.md".to_owned(),
                SearchEntry {
                    description: Some("Demo skill"),
                    uri: Some("skill://demo/SKILL.md"),
                    ..Default::default()
                },
            ),
            (
                "prompts/summarize.json".to_owned(),
                SearchEntry {
                    name: Some("summarize"),
                    description: Some("Summarize a topic"),
                    ..Default::default()
                },
            ),
            (
                "weather/tools/forecast".to_owned(),
                SearchEntry {
                    name: Some("forecast"),
                    ..Default::default()
                },
            ),
        ];
        script(Path::new("/a b/mcpstore"), &rows, &CatalogBudget::default()).unwrap()
    }

    fn search(mut script: &[u8], args: &[&str]) -> Result<String> {
        let mut out = Vec::new();
        let mut scopes = [false; SCOPES.len()];
        for arg in args {
            if let Some(scope) = arg
                .strip_prefix("--")
                .and_then(|flag| SCOPES.iter().position(|name| *name == flag))
            {
                scopes[scope] = true;
            }
        }
        if !scopes.contains(&true) {
            scopes[..NAMESPACES.len()].fill(true);
        }
        matching(&mut script, &scopes, args.last().unwrap(), &mut out)?;
        Ok(String::from_utf8(out).unwrap())
    }

    #[test]
    fn index_covers_merged_namespaces_in_upstream_order() {
        let script = index();
        assert!(script.starts_with(b"#!/bin/bash\n# Search published MCP names and descriptions. Run with --help for usage.\nexec '/a b/mcpstore' fs search \"$0\" -- \"$@\"\n\n# Catalog snapshot\n"));
        let rows: Vec<&str> = std::str::from_utf8(&script)
            .unwrap()
            .lines()
            .filter(|line| line.starts_with(ROW))
            .collect();
        assert_eq!(
            rows,
            [
                "#[\"tools/forecast\",\"forecast\\u0000weather by city\"]",
                "#[\"tools/lookup\",\"lookup\"]",
                "#[\"resources/guide/intro\",\"intro\\u0000docs://guide/intro\"]",
                // Tree order: the directory comes before the sibling file.
                "#[\"resources/guide.pdf\",\"guide.pdf\\u0000docs://guide.pdf\"]",
                "#[\"resources/weather/today\",\"today\\u0000weather://today\"]",
                "#[\"skills/demo/SKILL.md\",\"demo\\u0000demo skill\"]",
                "#[\"prompts/summarize.json\",\"summarize\\u0000summarize a topic\"]",
            ]
        );
    }

    #[test]
    fn default_scope_excludes_prompts_and_matches_literals() {
        let script = index();
        assert_eq!(search(&script, &["city"]).unwrap(), "tools/forecast\n");
        assert_eq!(
            search(&script, &["SKILL"]).unwrap(),
            "skills/demo/SKILL.md\n"
        );
        assert_eq!(
            search(&script, &["--prompts", "topic"]).unwrap(),
            "prompts/summarize.json\n"
        );
        assert_eq!(search(&script, &["summarize"]).unwrap(), "");
        assert_eq!(
            search(&script, &["--tools", "--prompts", "a"]).unwrap(),
            "tools/forecast\nprompts/summarize.json\n"
        );
    }
}

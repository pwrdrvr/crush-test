use super::*;
use std::io::{Read, Write};
use zip::{ZipArchive, ZipWriter, write::SimpleFileOptions};

pub(super) const NAMES: &[&str] = &[
    "README.md",
    "explore.html",
    "trials.csv",
    "pairs.csv",
    "summary.csv",
    "capacity.md",
    "repeatability.md",
    "evidence.json",
    "crossover.svg",
    "lane-spread.csv",
    "lane-spread.svg",
    "backlog.csv",
    "backlog.svg",
    "historical.csv",
    "deadlines.csv",
    "lambda.csv",
    "transport.csv",
    "busy-intervals.csv",
    "medium-intervals.csv",
];

fn private(s: &str) -> bool {
    if ["arn:aws:", "/Users/", "/home/", "X-Amz-Signature="]
        .iter()
        .any(|needle| s.contains(needle))
    {
        return true;
    }
    let word = |c: char| c.is_alphanumeric() || c == '_';
    for token in s.split(|c| !word(c) && c != '.' && c != '-') {
        if token.split('.').count() == 4
            && token
                .split('.')
                .all(|p| (1..=3).contains(&p.len()) && p.bytes().all(|b| b.is_ascii_digit()))
        {
            return true;
        }
    }
    for (start, c) in s.char_indices() {
        if !word(c) || s[..start].chars().next_back().is_some_and(word) {
            continue;
        }
        let tail = &s[start..];
        let token = tail.split(|ch| !word(ch)).next().unwrap();
        if token.len() == 12 && token.bytes().all(|b| b.is_ascii_digit()) {
            return true;
        }
        if token.len() == 20
            && (token.starts_with("AKIA") || token.starts_with("ASIA"))
            && token
                .bytes()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
        {
            return true;
        }
        if matches!(token, "i" | "vol" | "sg" | "subnet" | "vpc")
            && let Some(rest) = tail[token.len()..].strip_prefix('-')
        {
            let id = rest.split(|ch| !word(ch)).next().unwrap();
            if (8..=17).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_hexdigit()) {
                return true;
            }
        }
    }
    false
}

fn portable_readme(mut input: &str) -> String {
    let mut result = String::new();
    while let Some((before, rest)) = input.split_once("](../README.md") {
        let (Some((prefix, label)), Some((_, after))) =
            (before.rsplit_once('['), rest.split_once(')'))
        else {
            break;
        };
        result.push_str(prefix);
        result.push_str(label);
        result.push_str(" in \x60bench/README.md\x60");
        input = after;
    }
    result.push_str(input);
    result
}

pub(super) fn package(files: &Files, target: &Path) -> Result<usize> {
    ensure!(
        files.has("evidence.json"),
        "packaging requires a closed export"
    );
    let mut temp = tempfile::NamedTempFile::new_in(target.parent().unwrap_or(Path::new(".")))?;
    let mut archive = ZipWriter::new(temp.as_file_mut());
    let options = SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated)
        .unix_permissions(0o644);
    let mut checksums = String::new();
    let mut count = 0;
    for &name in NAMES {
        let Some(data) = files.0.get(name) else {
            continue;
        };
        ensure!(!private(data), "check {name} for private identifiers");
        let readme;
        let payload = if name == "README.md" {
            readme = portable_readme(data);
            &readme
        } else {
            data
        };
        checksums.push_str(&format!("{}  {name}\n", hash(payload)));
        archive.start_file(name, options)?;
        archive.write_all(payload.as_bytes())?;
        count += 1;
    }
    archive.start_file("SHA256SUMS", options)?;
    archive.write_all(checksums.as_bytes())?;
    archive.finish()?;
    let mut zip = ZipArchive::new(temp.reopen()?)?;
    ensure!(zip.len() == count + 1, "incomplete archive");
    for i in 0..zip.len() {
        let mut entry = zip.by_index(i)?;
        let mut content = String::new();
        entry.read_to_string(&mut content)?;
        let name = entry.name()?;
        if name == "SHA256SUMS" {
            ensure!(content == checksums, "corrupt archive index");
        } else {
            ensure!(
                checksums.contains(&format!("{}  {name}\n", hash(&content))),
                "corrupt archive entry"
            );
        }
    }
    drop(zip);
    temp.persist_noclobber(target)?;
    Ok(count)
}

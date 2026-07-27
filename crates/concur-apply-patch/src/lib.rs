//! Minimal in-process implementation of the Codex `apply_patch` text format.
//!
//! The grammar markers and sequence-matching behavior are derived from
//! OpenAI Codex's Apache-2.0 `codex-rs/apply-patch` crate at commit
//! fbe65995bbcd4da249cfdafe0300ac3cb2cb3b3c. Concur intentionally carries
//! only the parsing and filesystem mutation behavior it calls directly.

use anyhow::{Context, Result, bail};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, PartialEq)]
enum Hunk {
    Add {
        path: PathBuf,
        content: String,
    },
    Delete {
        path: PathBuf,
    },
    Update {
        path: PathBuf,
        move_to: Option<PathBuf>,
        chunks: Vec<Chunk>,
    },
}

#[derive(Debug, PartialEq)]
struct Chunk {
    anchor: Option<String>,
    old: Vec<String>,
    new: Vec<String>,
    end_of_file: bool,
}

pub fn apply_patch(patch: &str, cwd: &Path) -> Result<String> {
    let hunks = parse(patch)?;
    let mut changed = Vec::new();
    for hunk in hunks {
        match hunk {
            Hunk::Add { path, content } => {
                let target = resolve(cwd, &path);
                if target.exists() {
                    bail!("file already exists: {}", target.display());
                }
                if let Some(parent) = target.parent() {
                    fs::create_dir_all(parent)?;
                }
                fs::write(&target, content)
                    .with_context(|| format!("write {}", target.display()))?;
                changed.push(format!("A {}", path.display()));
            }
            Hunk::Delete { path } => {
                let target = resolve(cwd, &path);
                fs::remove_file(&target).with_context(|| format!("delete {}", target.display()))?;
                changed.push(format!("D {}", path.display()));
            }
            Hunk::Update {
                path,
                move_to,
                chunks,
            } => {
                let source = resolve(cwd, &path);
                let original = fs::read_to_string(&source)
                    .with_context(|| format!("read {}", source.display()))?;
                let updated = apply_chunks(&original, &chunks)
                    .with_context(|| format!("update {}", source.display()))?;
                let target = move_to
                    .as_ref()
                    .map(|p| resolve(cwd, p))
                    .unwrap_or_else(|| source.clone());
                if let Some(parent) = target.parent() {
                    fs::create_dir_all(parent)?;
                }
                fs::write(&target, updated)
                    .with_context(|| format!("write {}", target.display()))?;
                if target != source {
                    fs::remove_file(&source)?;
                }
                changed.push(format!("M {}", move_to.as_ref().unwrap_or(&path).display()));
            }
        }
    }
    Ok(format!("Done!\n{}\n", changed.join("\n")))
}

fn resolve(cwd: &Path, path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_owned()
    } else {
        cwd.join(path)
    }
}

fn parse(patch: &str) -> Result<Vec<Hunk>> {
    let lines: Vec<&str> = patch
        .trim()
        .lines()
        .map(|line| line.trim_end_matches('\r'))
        .collect();
    if lines.first().map(|line| line.trim()) != Some("*** Begin Patch") {
        bail!("the first line must be '*** Begin Patch'");
    }
    if lines.last().map(|line| line.trim()) != Some("*** End Patch") {
        bail!("the last line must be '*** End Patch'");
    }
    let mut index = 1;
    let mut hunks = Vec::new();
    while index + 1 < lines.len() {
        let line = lines[index].trim();
        if let Some(path) = line.strip_prefix("*** Add File: ") {
            index += 1;
            let mut content = Vec::new();
            while index + 1 < lines.len() && !lines[index].starts_with("*** ") {
                let Some(value) = lines[index].strip_prefix('+') else {
                    bail!("invalid add line {}: expected '+'", index + 1);
                };
                content.push(value);
                index += 1;
            }
            hunks.push(Hunk::Add {
                path: path.into(),
                content: format!("{}\n", content.join("\n")),
            });
        } else if let Some(path) = line.strip_prefix("*** Delete File: ") {
            hunks.push(Hunk::Delete { path: path.into() });
            index += 1;
        } else if let Some(path) = line.strip_prefix("*** Update File: ") {
            index += 1;
            let mut move_to = None;
            if let Some(path) = lines
                .get(index)
                .and_then(|line| line.trim().strip_prefix("*** Move to: "))
            {
                move_to = Some(path.into());
                index += 1;
            }
            let mut chunks = Vec::new();
            while index + 1 < lines.len()
                && !lines[index].starts_with("*** Add File: ")
                && !lines[index].starts_with("*** Delete File: ")
                && !lines[index].starts_with("*** Update File: ")
                && lines[index].trim() != "*** End Patch"
            {
                let marker = lines[index];
                if !marker.starts_with("@@") {
                    bail!("invalid update line {}: expected '@@'", index + 1);
                }
                let anchor = marker.strip_prefix("@@ ").map(ToOwned::to_owned);
                index += 1;
                let mut old = Vec::new();
                let mut new = Vec::new();
                let mut eof = false;
                while index + 1 < lines.len()
                    && !lines[index].starts_with("@@")
                    && !lines[index].starts_with("*** Add File: ")
                    && !lines[index].starts_with("*** Delete File: ")
                    && !lines[index].starts_with("*** Update File: ")
                    && lines[index].trim() != "*** End Patch"
                {
                    let diff = lines[index];
                    if diff == "*** End of File" {
                        eof = true;
                        index += 1;
                        break;
                    }
                    let (prefix, value) = diff
                        .split_at_checked(1)
                        .ok_or_else(|| anyhow::anyhow!("empty diff line {}", index + 1))?;
                    match prefix {
                        " " => {
                            old.push(value.into());
                            new.push(value.into());
                        }
                        "-" => old.push(value.into()),
                        "+" => new.push(value.into()),
                        _ => bail!("invalid diff line {}", index + 1),
                    }
                    index += 1;
                }
                chunks.push(Chunk {
                    anchor,
                    old,
                    new,
                    end_of_file: eof,
                });
            }
            hunks.push(Hunk::Update {
                path: path.into(),
                move_to,
                chunks,
            });
        } else {
            bail!(
                "invalid patch marker at line {}: {}",
                index + 1,
                lines[index]
            );
        }
    }
    if hunks.is_empty() {
        bail!("patch must contain at least one file operation");
    }
    Ok(hunks)
}

fn apply_chunks(original: &str, chunks: &[Chunk]) -> Result<String> {
    let trailing_newline = original.ends_with('\n');
    let mut lines: Vec<String> = original.lines().map(ToOwned::to_owned).collect();
    let mut cursor = 0;
    for chunk in chunks {
        let search_start = if let Some(anchor) = &chunk.anchor {
            find_line(&lines, anchor, cursor)
                .map(|position| position + 1)
                .ok_or_else(|| anyhow::anyhow!("context anchor not found: {anchor}"))?
        } else {
            cursor
        };
        let position = if chunk.end_of_file {
            let start = lines.len().saturating_sub(chunk.old.len());
            matches_at(&lines, &chunk.old, start).then_some(start)
        } else {
            find_sequence(&lines, &chunk.old, search_start)
        }
        .ok_or_else(|| anyhow::anyhow!("expected patch context was not found"))?;
        let replacement_len = chunk.new.len();
        lines.splice(position..position + chunk.old.len(), chunk.new.clone());
        cursor = position + replacement_len;
    }
    let mut output = lines.join("\n");
    if trailing_newline || !output.is_empty() {
        output.push('\n');
    }
    Ok(output)
}

fn find_line(lines: &[String], needle: &str, start: usize) -> Option<usize> {
    lines
        .iter()
        .enumerate()
        .skip(start)
        .find(|(_, line)| equivalent(line, needle))
        .map(|(index, _)| index)
}

fn find_sequence(lines: &[String], needle: &[String], start: usize) -> Option<usize> {
    if needle.is_empty() {
        return Some(start.min(lines.len()));
    }
    (start..=lines.len().saturating_sub(needle.len()))
        .find(|&index| matches_at(lines, needle, index))
}

fn matches_at(lines: &[String], needle: &[String], index: usize) -> bool {
    index + needle.len() <= lines.len()
        && lines[index..index + needle.len()]
            .iter()
            .zip(needle)
            .all(|(a, b)| equivalent(a, b))
}

fn equivalent(left: &str, right: &str) -> bool {
    left == right || left.trim_end() == right.trim_end() || left.trim() == right.trim()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn applies_add_update_move_and_delete() {
        let temp = tempfile::tempdir().unwrap();
        apply_patch(
            "*** Begin Patch\n*** Add File: a.txt\n+one\n+two\n*** End Patch",
            temp.path(),
        )
        .unwrap();
        apply_patch("*** Begin Patch\n*** Update File: a.txt\n*** Move to: b.txt\n@@\n one\n-two\n+three\n*** End Patch", temp.path()).unwrap();
        assert_eq!(
            fs::read_to_string(temp.path().join("b.txt")).unwrap(),
            "one\nthree\n"
        );
        apply_patch(
            "*** Begin Patch\n*** Delete File: b.txt\n*** End Patch",
            temp.path(),
        )
        .unwrap();
        assert!(!temp.path().join("b.txt").exists());
    }
}

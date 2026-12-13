use super::{delta_index_path, parse_u64, rust_error};
use rustblade::{
    block_table::DOC_PATH_FILENAME_MAX, index_serializer::IndexSerializer, Document, IndexContext,
};
use serde_json::Value;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::Instant;

const PREFIX: &str = "wiki:";

fn input_error(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message.into())
}

fn identifier(value: &Value) -> Option<String> {
    value
        .as_str()
        .map(str::to_owned)
        .or_else(|| (value.is_i64() || value.is_u64()).then(|| value.to_string()))
}

fn collect_shards(root: &Path, shards: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            collect_shards(&path, shards);
        } else if path.is_file() && entry.file_name().to_string_lossy().starts_with("wiki_") {
            shards.push(path);
        }
    }
}

fn save_batch(
    index: &Path,
    staged: &Path,
    delta: &Path,
    documents: &mut Vec<Document>,
) -> io::Result<()> {
    {
        let mut batch = IndexContext::with_path_and_load_delta(None, false);
        for doc in documents.iter() {
            batch.AddDocument(doc, true);
        }
        batch
            .SaveIndex(&staged.to_string_lossy())
            .map_err(rust_error)?;
    }
    documents.clear();
    if !IndexSerializer::IsValidIndex(&index.to_string_lossy()) {
        return fs::rename(staged, index);
    }
    let _ = fs::remove_file(delta);
    fs::rename(staged, delta)?;
    let mut context = IndexContext::with_path(Some(index.to_string_lossy().into_owned()));
    context
        .Merge(&index.to_string_lossy())
        .map_err(rust_error)?;
    let _ = fs::remove_file(delta);
    Ok(())
}

pub(super) fn build(index: &Path, args: &[String]) -> io::Result<()> {
    const USAGE: &str = "Usage: moon [-idx <index>] -wiki-build -data <root> [-limit N] [-b 10000]";
    let (mut root, mut limit, mut batch_size) = (None, 0, 10000);
    let mut args = args.iter().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-data" => {
                root = Some(
                    args.next()
                        .filter(|s| !s.is_empty())
                        .ok_or_else(|| input_error(USAGE))?,
                )
            }
            "-limit" => {
                let message = "-limit must be a non-negative integer";
                limit = parse_u64(args.next().ok_or_else(|| input_error(message))?, message)?;
            }
            "-b" => {
                let message = "-b must be a positive integer";
                batch_size = args
                    .next()
                    .and_then(|n| n.parse::<usize>().ok())
                    .filter(|&n| n > 0)
                    .ok_or_else(|| input_error(message))?;
                if batch_size < 10000 {
                    return Err(input_error(
                        "-b must be at least 10000 for indexing performance",
                    ));
                }
            }
            _ => return Err(input_error(format!("Unknown wiki build option: {arg}"))),
        }
    }
    let root = root.ok_or_else(|| input_error(USAGE))?;
    let directory = Path::new(root)
        .canonicalize()
        .ok()
        .filter(|path| path.is_dir())
        .ok_or_else(|| input_error(format!("Wiki data root is not a directory: {root}")))?;
    let mut shards = Vec::new();
    collect_shards(&directory, &mut shards);
    shards.sort_by(|left, right| left.to_string_lossy().cmp(&right.to_string_lossy()));
    if shards.is_empty() {
        return Err(input_error(format!(
            "No WikiExtractor shards named wiki_* found under {root}"
        )));
    }

    let mut staged = index.as_os_str().to_owned();
    staged.push(".batch.tmp");
    let staged = PathBuf::from(staged);
    let delta = delta_index_path(index);
    for file in [index, &staged, &delta] {
        let _ = fs::remove_file(file);
    }
    let started = Instant::now();
    let (mut indexed, mut skipped, mut batches) = (0, 0, 0);
    let mut batch = Vec::new();
    let mut flush = |batch: &mut Vec<Document>| -> io::Result<()> {
        if batch.is_empty() {
            return Ok(());
        }
        println!("  writing wiki batch {} docs={}", batches + 1, batch.len());
        save_batch(index, &staged, &delta, batch)?;
        batches += 1;
        Ok(())
    };
    'shards: for shard in &shards {
        let relative = shard
            .canonicalize()
            .ok()
            .and_then(|path| path.strip_prefix(&directory).ok().map(Path::to_owned));
        let Some(relative) = relative else {
            eprintln!(
                "Skipping shard with invalid relative path: {}",
                shard.display()
            );
            skipped += 1;
            continue;
        };
        let relative = relative.to_string_lossy().replace('\\', "/");
        let Ok(file) = File::open(shard) else {
            eprintln!("Skipping unreadable shard: {}", shard.display());
            skipped += 1;
            continue;
        };
        println!("  reading {relative}");
        let mut input = BufReader::new(file);
        let mut offset = 0u64;
        let mut line = Vec::new();
        loop {
            line.clear();
            let length = input.read_until(b'\n', &mut line)?;
            if length == 0 {
                break;
            }
            let record = serde_json::from_slice::<Value>(&line)
                .ok()
                .and_then(|value| {
                    identifier(&value["id"])?;
                    identifier(&value["revid"])?;
                    Some((
                        value["url"].as_str()?.to_owned(),
                        value["title"].as_str()?.to_owned(),
                        value["text"].as_str()?.to_owned(),
                    ))
                });
            let locator = format!("{PREFIX}{relative}#{offset}:{length}");
            offset += length as u64;
            let Some((url, title, body)) = record else {
                skipped += 1;
                continue;
            };
            if locator.rsplit('/').next().unwrap().len() > DOC_PATH_FILENAME_MAX {
                return Err(input_error(format!(
                    "Wiki locator exceeds persisted path tail capacity: {locator}"
                )));
            }
            batch.push(Document {
                doc_id: indexed,
                path: locator,
                url,
                title,
                body,
                ..Default::default()
            });
            indexed += 1;
            if batch.len() >= batch_size {
                flush(&mut batch)?;
            }
            if limit != 0 && indexed >= limit {
                break 'shards;
            }
        }
    }
    if indexed == 0 {
        return Err(input_error(
            "WikiExtractor shards contained no valid documents",
        ));
    }
    flush(&mut batch)?;
    let mut verification = IndexContext::with_path_and_load_delta(None, false);
    verification
        .LoadIndex(&index.to_string_lossy())
        .map_err(rust_error)?;
    if verification.DocumentCount() != indexed {
        return Err(io::Error::other(format!(
            "Wiki index verification failed: expected {indexed} documents, loaded {}",
            verification.DocumentCount()
        )));
    }
    print!(
        "Wiki build complete docs={indexed} shards={} batches={batches}",
        shards.len()
    );
    if skipped != 0 {
        print!(" skipped={skipped}");
    }
    println!(
        " elapsed_ms={} index={}",
        started.elapsed().as_millis(),
        index.display()
    );
    Ok(())
}

pub(super) struct Preview {
    pub id: String,
    pub title: String,
    pub url: String,
    pub text: String,
}

pub(super) fn preview(root: Option<&Path>, locator: &str) -> Option<Preview> {
    let (relative, range) = locator.strip_prefix(PREFIX)?.rsplit_once('#')?;
    if relative.is_empty()
        || relative.starts_with('/')
        || relative.contains(['\\', ':'])
        || relative.split('/').any(|part| matches!(part, "." | ".."))
    {
        return None;
    }
    let (offset, length) = range.split_once(':')?;
    let decimal = |s: &str| {
        if !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) {
            s.parse::<u64>().ok()
        } else {
            None
        }
    };
    let (offset, length) = (decimal(offset)?, decimal(length)?);
    let mut file = File::open(root?.join(relative)).ok()?;
    let size = file.metadata().ok()?.len();
    if length == 0 || offset > size || length > size - offset || length > isize::MAX as u64 {
        return None;
    }
    file.seek(SeekFrom::Start(offset)).ok()?;
    let mut bytes = Vec::new();
    if file.take(length).read_to_end(&mut bytes).ok()? as u64 != length {
        return None;
    }
    let value: Value = serde_json::from_slice(&bytes).ok()?;
    Some(Preview {
        id: identifier(&value["id"])?,
        title: value["title"].as_str()?.into(),
        url: value["url"].as_str()?.into(),
        text: value["text"].as_str()?.into(),
    })
}

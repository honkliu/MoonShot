use rustblade::block_table::{
    DocDataDecodeScore, DocDataEntry, HeadTermEntry, IndexFileHeader, LeafTermBlock, LeafTermEntry,
    DOC_PATH_MAX, DOC_PATH_OFFSET, DOC_REC_SIZE, HEAD_TERM_KEY_MAX, INDEX_FILE_HEADER_SIZE,
    INDEX_FILE_MAGIC, INDEX_FORMAT_VERSION, LEAF_TERM_DATA_OFFSET, LEAF_TERM_DIRECTORY_COUNT,
    LEAF_TERM_ENTRY_SIZE, PAGE_SIZE,
};
use std::collections::HashMap;
use std::fs::File;
use std::io::{self, Read, Write};
use std::mem::offset_of;

const REFERENCE: &str = include_str!("../../../Tools/moon_inspect.cpp");

fn u16_at(bytes: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes(bytes[offset..offset + 2].try_into().unwrap())
}

fn u32_at(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap())
}

fn section(bytes: &[u8], offset: u64, count: u64, size: usize) -> Option<&[u8]> {
    let offset = usize::try_from(offset).ok()?;
    let count = usize::try_from(count).ok()?;
    bytes.get(offset..offset.checked_add(count.checked_mul(size)?)?)
}

fn escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn path(doc: &[u8]) -> String {
    let length = usize::from(u16_at(doc, offset_of!(DocDataEntry, DDE_PathLength)));
    if length > DOC_PATH_MAX {
        return String::new();
    }
    escape(&String::from_utf8_lossy(
        &doc[DOC_PATH_OFFSET..DOC_PATH_OFFSET + length],
    ))
}

fn postings(mut bytes: &[u8]) -> Vec<(u64, u8)> {
    let mut result = Vec::new();
    while !bytes.is_empty() && result.len() < 12 {
        let mut id = 0;
        for shift in (0..64).step_by(7) {
            let Some((&byte, rest)) = bytes.split_first() else {
                return result;
            };
            bytes = rest;
            id |= u64::from(byte & 127) << shift;
            if byte & 128 == 0 {
                break;
            }
        }
        let Some((&tf, rest)) = bytes.split_first() else {
            break;
        };
        bytes = rest;
        result.push((id, tf));
    }
    result
}

fn general(value: f32) -> String {
    if value == 0.0 {
        return value.to_string();
    }
    let scientific = format!("{value:.5e}");
    let (digits, exponent) = scientific.split_once('e').unwrap();
    let exponent: i32 = exponent.parse().unwrap();
    if !(-4..6).contains(&exponent) {
        return format!(
            "{}e{exponent:+03}",
            digits.trim_end_matches('0').trim_end_matches('.')
        );
    }
    let precision = (5 - exponent) as usize;
    let text = format!("{value:.precision$}");
    if precision == 0 {
        text
    } else {
        text.trim_end_matches('0').trim_end_matches('.').into()
    }
}

struct Index<'a> {
    bytes: &'a [u8],
    header: IndexFileHeader,
    directory: Vec<HeadTermEntry>,
    pages: Vec<Vec<LeafTermEntry>>,
    documents: &'a [u8],
    blocks: &'a [u8],
}

fn parse(bytes: &[u8]) -> Result<Index<'_>, String> {
    if bytes.len() < INDEX_FILE_HEADER_SIZE {
        return Err("File too small".into());
    }
    if &bytes[..8] != INDEX_FILE_MAGIC {
        return Err("Bad magic".into());
    }
    let version = u32_at(bytes, 8);
    if version != INDEX_FORMAT_VERSION {
        return Err(format!("Unsupported version {version}"));
    }
    let h = IndexFileHeader::parse(bytes).map_err(|e| e.to_string())?;
    let directory = section(
        bytes,
        h.IFH_HeadTermEntryOffset,
        h.IFH_HeadTermEntryCount,
        32,
    )
    .unwrap_or_default()
    .as_chunks::<32>()
    .0
    .iter()
    .filter_map(|entry| HeadTermEntry::from_bytes(entry))
    .collect();
    let mut pages = Vec::new();
    for page in section(
        bytes,
        h.IFH_LeafTermBlockOffset,
        h.IFH_LeafTermBlockCount,
        PAGE_SIZE,
    )
    .unwrap_or_default()
    .as_chunks::<PAGE_SIZE>()
    .0
    {
        let block = LeafTermBlock::from_bytes(page).unwrap();
        let count = usize::from(block.LTB_Directory[LEAF_TERM_DIRECTORY_COUNT - 1]);
        if count >= LEAF_TERM_DIRECTORY_COUNT {
            return Err("Corrupt leaf term page: truncated entries".into());
        }
        let mut terms = Vec::new();
        for i in 0..count {
            let offset = usize::from(block.LTB_Directory[i]);
            if offset < LEAF_TERM_DATA_OFFSET || offset + LEAF_TERM_ENTRY_SIZE > PAGE_SIZE {
                return Err("Corrupt leaf term page: missing entry header".into());
            }
            let len = usize::from(page[offset + LEAF_TERM_ENTRY_SIZE - 1]);
            if len > HEAD_TERM_KEY_MAX || offset + LEAF_TERM_ENTRY_SIZE + len > PAGE_SIZE {
                return Err("Corrupt leaf term page: bad entry length".into());
            }
            terms.push(
                block
                    .entry(i)
                    .ok_or("Corrupt leaf term page: bad entry length")?,
            );
        }
        pages.push(terms);
    }
    let documents =
        section(bytes, h.IFH_DocDataOffset, h.IFH_NumDocuments, DOC_REC_SIZE).unwrap_or_default();
    let blocks = usize::try_from(h.IFH_IndexBlockOffset)
        .ok()
        .and_then(|offset| bytes.get(offset..))
        .map(|bytes| {
            &bytes[..(h.IFH_IndexBlockCount.min((bytes.len() / PAGE_SIZE) as u64) as usize)
                * PAGE_SIZE]
        })
        .unwrap_or_default();
    Ok(Index {
        bytes,
        header: h,
        directory,
        pages,
        documents,
        blocks,
    })
}

fn emit(mut out: impl Write, index: Index<'_>, name: &str) -> io::Result<()> {
    let css = REFERENCE
        .split_once("R\"css(")
        .unwrap()
        .1
        .split_once(")css\"")
        .unwrap()
        .0
        .replace("\r\n", "\n");
    let script = REFERENCE
        .split_once("</div><script>")
        .unwrap()
        .1
        .split_once("</script>")
        .unwrap()
        .0;
    let h = index.header;
    write!(out, "<!DOCTYPE html><html><head><meta charset='utf-8'><title>moon_inspect</title><style>{css}</style></head><body>")?;
    write!(
        out,
        "<h1>moon_inspect <span class='dim'>{}</span></h1>",
        escape(name)
    )?;
    write!(out, "<div class='tabs'><button class='tab active' onclick=\"tab('header',this)\">Header</button><button class='tab' onclick=\"tab('terms',this)\">Leaf Terms</button><button class='tab' onclick=\"tab('docs',this)\">DocData</button><button class='tab' onclick=\"tab('blocks',this)\">IndexEntry Blocks</button></div>")?;
    write!(
        out,
        "<div class='panel active' id='header'><div class='grid'>"
    )?;
    for (key, value) in [
        ("Version", h.IFH_Version.to_string()),
        ("Documents", h.IFH_NumDocuments.to_string()),
        ("Average DocLength", format!("{:.6}", h.IFH_AvgDocLength)),
        ("Terms", h.IFH_NumTerms.to_string()),
        (
            "HeadTermEntry",
            format!(
                "0x{:016X} count={}",
                h.IFH_HeadTermEntryOffset, h.IFH_HeadTermEntryCount
            ),
        ),
        (
            "LeafTermBlock",
            format!(
                "0x{:016X} count={}",
                h.IFH_LeafTermBlockOffset, h.IFH_LeafTermBlockCount
            ),
        ),
        (
            "DocData",
            format!(
                "0x{:016X} count={}",
                h.IFH_DocDataOffset, h.IFH_NumDocuments
            ),
        ),
        (
            "IndexEntry blocks",
            format!(
                "0x{:016X} count={}",
                h.IFH_IndexBlockOffset, h.IFH_IndexBlockCount
            ),
        ),
        ("File size", format!("{} B", index.bytes.len())),
    ] {
        write!(
            out,
            "<div class='kv'><b>{key}</b><span class='mono'>{value}</span></div>"
        )?;
    }
    write!(out, "</div></div><div class='panel' id='terms'><h3>Term Directory</h3><table><tr><th>Leaf block</th><th>First term</th></tr>")?;
    for entry in &index.directory {
        write!(
            out,
            "<tr><td class='num'>{}</td><td class='mono key'>{}</td></tr>",
            entry.HTE_LeafTermBlockID,
            escape(entry.first_term())
        )?;
    }
    write!(out, "</table><h3>LeafTermBlocks</h3>")?;
    let mut by_block = HashMap::<u32, Vec<&LeafTermEntry>>::new();
    for (id, page) in index.pages.iter().enumerate() {
        write!(out, "<div class='card open'><div class='card-h'>LeafTermBlock <span class='num'>{id}</span> <span class='dim'>{} entries</span></div><div class='card-b'>", page.len())?;
        write!(out, "<table><tr><th>Term</th><th>df</th><th>IndexEntryBlk</th><th>Off</th><th>Len</th><th>Cont</th></tr>")?;
        for term in page {
            by_block
                .entry(term.LTE_IndexBlockID)
                .or_default()
                .push(term);
            write!(out, "<tr onclick=\"showBlock({})\"><td class='mono key'>{}</td><td class='num'>{}</td><td class='num'>{}</td><td class='num'>{}</td><td class='num'>{}</td><td class='num'>{}</td></tr>",
                term.LTE_IndexBlockID, escape(&term.LTE_Term), term.LTE_DocFreq, term.LTE_IndexBlockID,
                term.LTE_IndexOffset, term.LTE_IndexLength, term.LTE_ContinuationBlockCount)?;
        }
        write!(out, "</table></div></div>")?;
    }
    write!(out, "</div><div class='panel' id='docs'><table><tr><th>DocID</th><th>Importance</th><th>DocLen</th><th>Path</th></tr>")?;
    let mut by_id = HashMap::new();
    for doc in index.documents.as_chunks::<DOC_REC_SIZE>().0 {
        let id = u32_at(doc, 0);
        by_id.entry(u64::from(id)).or_insert(doc);
        write!(out, "<tr><td class='mono num'>{id}</td><td class='num'>{}</td><td class='num'>{}</td><td class='path'>{}</td></tr>",
            general(DocDataDecodeScore(u16_at(doc, offset_of!(DocDataEntry, DDE_StaticRank)))),
            u32_at(doc, offset_of!(DocDataEntry, DDE_BodyLength)), path(doc))?;
    }
    write!(out, "</table></div><div class='panel' id='blocks'>")?;
    for (seq, page) in index.blocks.as_chunks::<PAGE_SIZE>().0.iter().enumerate() {
        let terms: Vec<_> = by_block
            .remove(&(seq as u32))
            .unwrap_or_default()
            .into_iter()
            .filter(|term| usize::from(term.LTE_IndexOffset) < PAGE_SIZE)
            .collect();
        write!(out, "<div class='card' id='blk{seq}'><div class='card-h' onclick='this.parentNode.classList.toggle(\"open\")'>IndexEntryBlock <span class='num'>{seq}</span><span class='dim'> {} starting terms</span></div><div class='card-b'>", terms.len())?;
        if !terms.is_empty() {
            write!(out, "<table><tr><th>Term</th><th>df</th><th>Off</th><th>Len</th><th>Decoded postings</th></tr>")?;
            for term in terms {
                let start = usize::from(term.LTE_IndexOffset);
                let sample = postings(
                    &page[start..(start + usize::from(term.LTE_IndexLength)).min(PAGE_SIZE)],
                );
                write!(out, "<tr><td class='mono key'>{}", escape(&term.LTE_Term))?;
                if term.LTE_ContinuationBlockCount > 0 {
                    write!(
                        out,
                        "<span class='badge more'>->{}</span>",
                        term.LTE_ContinuationBlockCount
                    )?;
                }
                write!(out, "</td><td class='num'>{}</td><td class='num'>{}</td><td class='num'>{}</td><td class='dim'>{} sample rows</td></tr>",
                    term.LTE_DocFreq, term.LTE_IndexOffset, term.LTE_IndexLength, sample.len())?;
                write!(out, "<tr><td></td><td colspan='4'><table class='postings'><tr><th>DocID</th><th>TF</th><th>Path</th></tr>")?;
                for (id, frequency) in sample {
                    let name = by_id.get(&id).map_or_else(
                        || "<span class='dim'>DocData not loaded for this DocID</span>".into(),
                        |&doc| path(doc),
                    );
                    write!(out, "<tr class='IndexEntry'><td class='mono num'>{id}</td><td class='num'>{frequency}</td><td class='path'>{name}</td></tr>")?;
                }
                write!(out, "</table></td></tr>")?;
            }
            write!(out, "</table>")?;
        }
        write!(out, "</div></div>")?;
    }
    write!(out, "</div><script>{script}</script></body></html>")
}

fn run(name: &str, output: Option<&str>) -> Result<(), String> {
    let mut file = File::open(name).map_err(|_| "Cannot open file")?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)
        .map_err(|_| "Cannot read file")?;
    let index = parse(&bytes)?;
    match output {
        Some(path) => {
            if let Ok(file) = File::create(path) {
                let _ = emit(io::BufWriter::new(file), index, name);
            }
        }
        None => {
            let _ = emit(io::BufWriter::new(io::stdout().lock()), index, name);
        }
    }
    Ok(())
}

fn main() -> std::process::ExitCode {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let Some(name) = args.first() else {
        eprintln!("usage: moon_inspect <index.idx> [-o report.html]");
        return std::process::ExitCode::from(2);
    };
    let output = args[1..]
        .windows(2)
        .rev()
        .find(|pair| pair[0] == "-o")
        .map(|pair| pair[1].as_str());
    match run(name, output) {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("moon_inspect: {error}");
            std::process::ExitCode::FAILURE
        }
    }
}

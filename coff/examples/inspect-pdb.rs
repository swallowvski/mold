// Reads the MSF container of a PDB file: the superblock, the stream directory,
// and the bytes of one stream. `lld-link` writes a PDB under `/DEBUG`, and
// before writing one ourselves we need to see what its bytes actually are --
// `llvm-pdbutil` prints summaries but not the numbers a writer has to fill in
// (段階4-B-v).
//
// The layout is the one in LLVM's MSF document: a 32-byte magic, then a
// superblock naming the block size, which of the two free block maps is live,
// the block count, the size of the stream directory, an unused word, and the
// block holding the list of blocks the directory occupies. The directory itself
// is a count, a size per stream, and a list of blocks per stream, and it
// occupies exactly the number of bytes the superblock states. Streams may be
// split across any blocks in any order.
//
//   cargo run -p mold-coff --example inspect-pdb -- min.pdb
//   cargo run -p mold-coff --example inspect-pdb -- min.pdb --stream=1 --len=96

use std::process::ExitCode;

const MAGIC: &[u8] = b"Microsoft C/C++ MSF 7.00\r\n\x1aDS\0\0\0";

fn u32_at(bytes: &[u8], at: usize) -> Option<u32> {
    let window = bytes.get(at..at + 4)?;
    Some(u32::from_le_bytes([window[0], window[1], window[2], window[3]]))
}

/// The directory as the superblock describes it: the bytes each stream holds
/// and the blocks each occupies.
struct Directory {
    sizes: Vec<u32>,
    blocks: Vec<Vec<u32>>,
}

/// Puts the blocks of one run back in order. A block past the end of the file
/// reads as zeroes, which the caller then sees as a short stream.
fn stitch(bytes: &[u8], block_size: usize, blocks: &[u32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(blocks.len() * block_size);
    for block in blocks {
        let start = *block as usize * block_size;
        match bytes.get(start..start + block_size) {
            Some(window) => out.extend_from_slice(window),
            None => out.resize(out.len() + block_size, 0),
        }
    }
    out
}

fn read_directory(
    bytes: &[u8],
    block_size: usize,
    directory_bytes: u32,
    map_block: u32,
) -> Option<Directory> {
    // The map block lists the blocks the directory occupies.
    let map_start = map_block as usize * block_size;
    let how_many = directory_bytes.div_ceil(block_size as u32) as usize;
    let mut dir_blocks = Vec::with_capacity(how_many);
    for index in 0..how_many {
        dir_blocks.push(u32_at(bytes, map_start + index * 4)?);
    }
    let directory = stitch(bytes, block_size, &dir_blocks);
    let count = u32_at(&directory, 0)? as usize;
    if count > 8192 {
        return None;
    }
    let mut sizes = Vec::with_capacity(count);
    let mut offset = 4;
    let mut needed = 4 + count * 4;
    for _ in 0..count {
        let size = u32_at(&directory, offset)?;
        offset += 4;
        needed += size.div_ceil(block_size as u32) as usize * 4;
        sizes.push(size);
    }
    if needed != directory_bytes as usize {
        return None;
    }
    let mut blocks = Vec::with_capacity(count);
    for size in &sizes {
        let how_many = size.div_ceil(block_size as u32) as usize;
        let mut list = Vec::with_capacity(how_many);
        for _ in 0..how_many {
            list.push(u32_at(&directory, offset)?);
            offset += 4;
        }
        blocks.push(list);
    }
    Some(Directory { sizes, blocks })
}

fn show(stream: &[u8], limit: usize) {
    let mut at = 0usize;
    while at < limit.min(stream.len()) {
        let end = (at + 16).min(stream.len());
        let row = &stream[at..end];
        let hex: Vec<String> = row.iter().map(|byte| format!("{byte:02x}")).collect();
        let text: String = row
            .iter()
            .map(|&byte| if byte.is_ascii_graphic() || byte == b' ' { byte as char } else { '.' })
            .collect();
        println!("  {at:04x}  {:<47}  {text}", hex.join(" "));
        at = end;
    }
}

fn main() -> ExitCode {
    let mut file = None;
    let mut dump: Option<usize> = None;
    let mut limit = 64usize;
    for arg in std::env::args().skip(1) {
        if let Some(rest) = arg.strip_prefix("--stream=") {
            dump = rest.parse().ok();
        } else if let Some(rest) = arg.strip_prefix("--len=") {
            limit = rest.parse().unwrap_or(64);
        } else if !arg.starts_with("--") {
            file = Some(arg);
        }
    }
    let Some(name) = file else {
        eprintln!("usage: inspect-pdb <file.pdb> [--stream=<id> [--len=<bytes>]]");
        return ExitCode::FAILURE;
    };
    let Ok(bytes) = std::fs::read(&name) else {
        eprintln!("inspect-pdb: {name}: the file could not be read");
        return ExitCode::FAILURE;
    };
    if !bytes.starts_with(MAGIC) {
        eprintln!("inspect-pdb: {name}: the MSF magic is not there");
        return ExitCode::FAILURE;
    }
    let (Some(block_size), Some(free_map), Some(blocks), Some(directory_bytes), _, Some(map_block)) = (
        u32_at(&bytes, 32),
        u32_at(&bytes, 36),
        u32_at(&bytes, 40),
        u32_at(&bytes, 44),
        u32_at(&bytes, 48),
        u32_at(&bytes, 52),
    ) else {
        eprintln!("inspect-pdb: {name}: the superblock is cut short");
        return ExitCode::FAILURE;
    };
    if !block_size.is_power_of_two() || !(512..=4096).contains(&block_size) {
        eprintln!("inspect-pdb: {name}: a block size of {block_size} is not one the format allows");
        return ExitCode::FAILURE;
    }
    println!(
        "{name}: block {block_size} bytes, {blocks} blocks, free block map at {free_map}, \
         directory {directory_bytes} bytes at block {map_block}"
    );
    if blocks as usize * block_size as usize > bytes.len() {
        eprintln!("inspect-pdb: {name}: it claims {blocks} blocks but holds {}", bytes.len());
        return ExitCode::FAILURE;
    }
    let Some(directory) = read_directory(&bytes, block_size as usize, directory_bytes, map_block)
    else {
        eprintln!("inspect-pdb: {name}: the stream directory could not be read");
        return ExitCode::FAILURE;
    };
    println!("{} streams:", directory.sizes.len());
    for (index, (size, list)) in directory.sizes.iter().zip(&directory.blocks).enumerate() {
        let where_: Vec<String> = list.iter().map(|block| block.to_string()).collect();
        println!("  {index:>3}: {size:>7} bytes in blocks [{}]", where_.join(","));
    }
    if let Some(index) = dump {
        let Some((size, list)) = directory.sizes.get(index).zip(directory.blocks.get(index)) else {
            eprintln!("inspect-pdb: {name}: there is no stream {index}");
            return ExitCode::FAILURE;
        };
        let mut stream = stitch(&bytes, block_size as usize, list);
        stream.truncate(*size as usize);
        // `--out=FILE` writes the stream verbatim. Hex dumps proved easy to
        // misread -- the ASCII gutter holds byte-looking pairs -- so substream
        // comparisons are done on raw bytes instead (段階4-B-xxxv).
        if let Some(path) =
            std::env::args().find_map(|arg| arg.strip_prefix("--out=").map(str::to_owned))
        {
            if let Err(err) = std::fs::write(&path, &stream) {
                eprintln!("inspect-pdb: {path}: {err}");
                return ExitCode::FAILURE;
            }
            println!("wrote {} bytes to {path}", stream.len());
            return ExitCode::SUCCESS;
        }
        println!("stream {index}: {size} bytes, shown up to {}", limit.min(stream.len()));
        show(&stream, limit);
    }
    ExitCode::SUCCESS
}

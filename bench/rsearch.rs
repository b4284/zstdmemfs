//! Search a file from its last line to its first: `rsearch REGEX FILE`.
//!
//! Seeks to the end, then goes back a chunk at a time and through each chunk line by line.
//! Prints the first line found, which is the last one that matches, and stops.

use std::fs::File;
use std::io::{self, Write};
use std::os::unix::fs::FileExt;
use std::process::ExitCode;

use regex::bytes::Regex;

const CHUNK: u64 = 128 << 10;

fn main() -> io::Result<ExitCode> {
    let args: Vec<String> = std::env::args().collect();
    let [_, regex, path] = &args[..] else {
        eprintln!("usage: rsearch REGEX FILE");
        return Ok(ExitCode::from(2));
    };
    let regex = Regex::new(regex).map_err(io::Error::other)?;
    let file = File::open(path)?;
    let Some(line) = search(&file, |line| regex.is_match(line))? else {
        return Ok(ExitCode::FAILURE);
    };
    io::stdout().write_all(&[&line[..], b"\n"].concat())?;
    Ok(ExitCode::SUCCESS)
}

fn search(file: &File, matches: impl Fn(&[u8]) -> bool) -> io::Result<Option<Vec<u8>>> {
    let end = file.metadata()?.len();
    let mut start = end;
    // What was read last, up to the end of the first line that is not known to be complete
    let mut buffer: Vec<u8> = Vec::new();
    while start > 0 {
        // Chunks start where blocks do
        let from = (start - 1) / CHUNK * CHUNK;
        let mut chunk = vec![0; (start - from) as usize];
        file.read_exact_at(&mut chunk, from)?;
        if start == end && chunk.last() == Some(&b'\n') {
            chunk.pop();
        }
        chunk.append(&mut buffer);
        buffer = chunk;
        start = from;
        while let Some(newline) = memchr::memrchr(b'\n', &buffer) {
            if matches(&buffer[newline + 1..]) {
                return Ok(Some(buffer.split_off(newline + 1)));
            }
            buffer.truncate(newline);
        }
    }
    Ok(matches(&buffer).then_some(buffer))
}

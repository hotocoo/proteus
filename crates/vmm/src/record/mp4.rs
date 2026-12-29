//! The little of MP4 the recorder reads: when each fragment begins. The writer's times run from
//! when the encoder started, so a file that begins later has them moved back to zero; left alone,
//! players show its length as including all that came before it.

use std::ops::Range;

/// Calls `found` for every box of `kind` under `within`, going into those that hold others.
fn each(data: &[u8], within: Range<usize>, kind: &[u8; 4], found: &mut impl FnMut(Range<usize>)) {
    let mut at = within.start;
    while let Some(head) = data.get(at..at + 8).filter(|_| at + 8 <= within.end) {
        let size = u32::from_be_bytes([head[0], head[1], head[2], head[3]]) as usize;
        if size < 8 || size > within.end - at {
            break;
        }
        let name = &head[4..];
        if name == kind {
            found(at + 8..at + size);
        } else if [b"moov", b"trak", b"mdia", b"moof", b"traf"]
            .iter()
            .any(|c| name == *c)
        {
            each(data, at + 8..at + size, kind, found);
        }
        at += size;
    }
}

fn number(data: &[u8], at: usize, bytes: usize) -> Option<u64> {
    let slice = data.get(at..at + bytes)?;
    Some(slice.iter().fold(0, |n, &b| n << 8 | u64::from(b)))
}

/// A track's number and how many ticks of its clock make a second.
pub type Timescale = (u32, u64);

/// The timescales a header gives its tracks.
pub fn timescales(header: &[u8]) -> Vec<Timescale> {
    let mut tracks = Vec::new();
    each(header, 0..header.len(), b"trak", &mut |trak| {
        let (mut id, mut scale) = (None, None);
        // Both hold two times first, of four or (version 1) eight bytes.
        let after_times = |body: Range<usize>| {
            let wide = header.get(body.start) == Some(&1);
            number(header, body.start + if wide { 20 } else { 12 }, 4)
        };
        each(header, trak.clone(), b"tkhd", &mut |b| id = after_times(b));
        each(header, trak, b"mdhd", &mut |b| scale = after_times(b));
        if let (Some(id), Some(scale @ 1..)) = (id, scale) {
            tracks.push((id as u32, scale));
        }
    });
    tracks
}

/// Calls `found` for each track's time in a fragment: the track, where the time is written, its
/// width and the time in ticks.
fn each_time(piece: &[u8], mut found: impl FnMut(u32, usize, usize, u64)) {
    each(piece, 0..piece.len(), b"traf", &mut |traf| {
        let mut track = None;
        each(piece, traf.clone(), b"tfhd", &mut |b| {
            track = number(piece, b.start + 4, 4).map(|id| id as u32);
        });
        each(piece, traf, b"tfdt", &mut |b| {
            let width = if piece.get(b.start) == Some(&1) { 8 } else { 4 };
            if let (Some(track), Some(time)) = (track, number(piece, b.start + 4, width)) {
                found(track, b.start + 4, width, time);
            }
        });
    });
}

/// Where each track of a fragment says it begins: the track, where the time is written, its width
/// and the time in ticks.
fn decode_times(piece: &[u8]) -> Vec<(u32, usize, usize, u64)> {
    let mut times = Vec::new();
    each_time(piece, |track, at, width, time| {
        times.push((track, at, width, time))
    });
    times
}

/// When a fragment begins, in seconds: the earliest of its tracks.
pub fn start(piece: &[u8], scales: &[Timescale]) -> Option<f64> {
    let mut earliest: Option<f64> = None;
    each_time(piece, |track, _, _, time| {
        if let Some((_, scale)) = scales.iter().find(|(id, _)| *id == track) {
            let at = time as f64 / *scale as f64;
            earliest = Some(earliest.map_or(at, |old| old.min(at)));
        }
    });
    earliest
}

/// Moves a fragment `by` seconds earlier, every track by the same, so sound stays with picture.
pub fn move_back(piece: &mut [u8], scales: &[Timescale], by: f64) {
    for (track, at, width, time) in decode_times(piece) {
        if let Some((_, scale)) = scales.iter().find(|(id, _)| *id == track) {
            let moved = time.saturating_sub((by * *scale as f64).round() as u64);
            piece[at..at + width].copy_from_slice(&moved.to_be_bytes()[8 - width..]);
        }
    }
}

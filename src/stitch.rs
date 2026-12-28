//! Stitch a sequence of overlapping frames into one tall image.
//!
//! Algorithm:
//!   1. **Scroll detection** via row-by-row voting: for every row in `prev`,
//!      find the best-matching row in `next` (full-width SAD, sampled every
//!      4th pixel).  Each match implies a scroll value; the most-voted scroll
//!      wins.  With ~600+ content rows voting, ambiguous blank/separator rows
//!      are overwhelmed by unique content rows (player names, text, etc.).
//!
//!   2. **Static bands**: rows at the top and bottom that never move (fixed
//!      headers, toolbars, footers) are detected so no cut lands in them.
//!
//!   3. **Seam finding**: within the overlap of the scrolling area, find the
//!      row where both frames are most pixel-similar (full-width SAD) and cut
//!      there, hiding any rendering differences at the stitch boundary.

use anyhow::{anyhow, Result};
use image::RgbaImage;
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};

/// Minimum number of row votes required to trust a scroll offset detection.
const MIN_SCROLL_VOTES: usize = 5;

// ── Row comparison helpers ───────────────────────────────────────────────────

/// Full-width SAD between one row of `a` and one row of `b`.
fn row_sad_full(a: &RgbaImage, ay: u32, b: &RgbaImage, by: u32) -> u64 {
    let w = a.width().min(b.width());
    let mut sad = 0u64;
    for x in 0..w {
        let pa = a.get_pixel(x, ay);
        let pb = b.get_pixel(x, by);
        sad += (pa[0] as i64 - pb[0] as i64).unsigned_abs();
        sad += (pa[1] as i64 - pb[1] as i64).unsigned_abs();
        sad += (pa[2] as i64 - pb[2] as i64).unsigned_abs();
    }
    sad
}

// ── Scroll offset detection ────────────────────────────────────────────────

/// RGB bytes of every 4th pixel of every row, packed contiguously so the
/// all-rows scan below runs over flat slices instead of `get_pixel` calls.
struct RowSamples {
    data: Vec<u8>,
    stride: usize,
}

impl RowSamples {
    fn new(img: &RgbaImage) -> Self {
        let w = img.width() as usize;
        let stride = w.div_ceil(4) * 3;
        let mut data = Vec::with_capacity(stride * img.height() as usize);
        for row in img.as_raw().chunks_exact(w * 4) {
            for px in row.chunks_exact(4).step_by(4) {
                data.extend_from_slice(&px[..3]);
            }
        }
        RowSamples { data, stride }
    }

    /// First `len` sampled bytes of row `y`.
    fn row(&self, y: usize, len: usize) -> &[u8] {
        &self.data[y * self.stride..y * self.stride + len]
    }
}

/// SAD between two sampled rows, giving up once the sum reaches `limit`
/// (the result is then some value >= `limit`).
fn sampled_sad_bounded(a: &[u8], b: &[u8], limit: u64) -> u64 {
    let mut sad = 0u64;
    for (ca, cb) in a.chunks(96).zip(b.chunks(96)) {
        sad += ca
            .iter()
            .zip(cb)
            .map(|(&x, &y)| x.abs_diff(y) as u32)
            .sum::<u32>() as u64;
        if sad >= limit {
            break;
        }
    }
    sad
}

/// Find scroll offset by scanning ALL rows of prev against ALL rows of next,
/// then voting.  Content rows (with unique text/graphics) vastly outnumber
/// ambiguous blank/separator rows, so the correct offset always wins.
#[cfg(test)]
fn find_scroll_offset(prev: &RgbaImage, next: &RgbaImage) -> Option<u32> {
    let votes = scroll_votes(&RowSamples::new(prev), &RowSamples::new(next), prev, next);
    pick_scroll(&votes)
}

/// Scroll candidates as `(scroll, votes)`, most-voted first.
fn scroll_votes(
    prev_s: &RowSamples,
    next_s: &RowSamples,
    prev: &RgbaImage,
    next: &RgbaImage,
) -> Vec<(usize, usize)> {
    let h = prev.height().min(next.height()) as usize;
    let w = prev.width().min(next.width()) as usize;
    if h < 32 || w < 8 {
        return Vec::new();
    }

    let len = w.div_ceil(4) * 3;
    let sampled_pixels = (w / 4) * 3;
    let threshold = sampled_pixels as u64; // avg SAD < 1.0 per sampled channel

    let mut votes: HashMap<usize, usize> = HashMap::new();
    // Identical prev rows (blank lines, repeated separators) have identical
    // best matches, so each distinct row is only scanned once.
    let mut memo: HashMap<&[u8], Option<usize>> = HashMap::new();

    for py in 0..h {
        let prow = prev_s.row(py, len);
        let best = *memo.entry(prow).or_insert_with(|| {
            // Only a match below `threshold` can vote, so it doubles as the
            // initial bound; the strict `<` keeps the first of any tied rows.
            let mut best_ny = None;
            let mut best_sad = threshold;
            for ny in 0..h {
                let sad = sampled_sad_bounded(prow, next_s.row(ny, len), best_sad);
                if sad < best_sad {
                    best_sad = sad;
                    best_ny = Some(ny);
                    if sad == 0 {
                        break; // nothing later can beat an exact match
                    }
                }
            }
            best_ny
        });

        if let Some(best_ny) = best {
            if py > best_ny {
                *votes.entry(py - best_ny).or_insert(0) += 1;
            }
        }
    }

    let mut sorted: Vec<(usize, usize)> = votes.into_iter().collect();
    // Ties broken by smaller scroll so the result doesn't depend on HashMap order.
    sorted.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    sorted
}

fn pick_scroll(sorted: &[(usize, usize)]) -> Option<u32> {
    // Log top candidates
    for &(s, count) in sorted.iter().take(3) {
        eprintln!("    scroll={} votes={}", s, count);
    }

    match sorted.first() {
        Some(&(s, count)) if count >= MIN_SCROLL_VOTES => {
            eprintln!("  stitch: scroll={} ({} votes)", s, count);
            Some(s as u32)
        }
        _ => {
            eprintln!("  stitch: no reliable scroll found");
            None
        }
    }
}

/// Run `f(i)` for every `i in 0..n` across all cores, returning results in order.
fn par_map<T: Send>(n: usize, f: impl Fn(usize) -> T + Sync) -> Vec<T> {
    let threads = std::thread::available_parallelism()
        .map_or(1, |t| t.get())
        .min(n.max(1));
    let next = AtomicUsize::new(0);
    let mut results: Vec<(usize, T)> = std::thread::scope(|scope| {
        let workers: Vec<_> = (0..threads)
            .map(|_| {
                scope.spawn(|| {
                    let mut out = Vec::new();
                    loop {
                        let i = next.fetch_add(1, Ordering::Relaxed);
                        if i >= n {
                            break out;
                        }
                        out.push((i, f(i)));
                    }
                })
            })
            .collect();
        workers
            .into_iter()
            .flat_map(|t| t.join().expect("stitch worker panicked"))
            .collect()
    });
    results.sort_by_key(|&(i, _)| i);
    results.into_iter().map(|(_, r)| r).collect()
}

// ── Static bands ─────────────────────────────────────────────────────────────

/// Number of rows at the top and bottom that are identical, in place, across
/// every consecutive pair of frames: fixed headers and footers, which appear in
/// each frame but must appear only once in the output.
fn static_bands(frames: &[RgbaImage]) -> (u32, u32) {
    let h = frames.iter().map(|f| f.height()).min().unwrap_or(0);
    let (mut top, mut bottom) = (h, h);
    for pair in frames.windows(2) {
        let same = |y: &u32| row_sad_full(&pair[0], *y, &pair[1], *y) == 0;
        top = (0..top).take_while(same).count() as u32;
        bottom = (h - bottom..h).rev().take_while(same).count() as u32;
    }
    // Frames with no difference at all have no scrolling area to protect.
    if top == h {
        (0, 0)
    } else {
        (top, bottom)
    }
}

// ── Seam finding ─────────────────────────────────────────────────────────────

/// Find the best seam row within the overlap region where both frames are most
/// pixel-similar.  Returns the cut row in next-frame coordinates, which is
/// never inside the static `top` or `bottom` bands of either frame.
fn find_seam(prev: &RgbaImage, next: &RgbaImage, scroll: u32, (top, bottom): (u32, u32)) -> u32 {
    let h = prev.height().min(next.height()) as usize;
    let s = scroll as usize;
    let top = top as usize;
    let overlap = h.saturating_sub(s + top + bottom as usize);
    if overlap < 4 {
        return top as u32;
    }

    // Search the middle 80% of the overlap (avoid edges with capture artifacts).
    let margin = overlap / 10;
    let search_start = margin.max(1);
    let search_end = (overlap - margin).min(overlap);

    let mut best_row = top + search_start;
    let mut best_sad = u64::MAX;

    for r in top + search_start..top + search_end {
        let sad = row_sad_full(prev, (s + r) as u32, next, r as u32);
        if sad < best_sad {
            best_sad = sad;
            best_row = r;
        }
    }

    eprintln!("  stitch: seam at row {} (sad={})", best_row, best_sad);
    best_row as u32
}

// ── Public entry point ─────────────────────────────────────────────────────

pub fn stitch_frames(frames: Vec<RgbaImage>) -> Result<RgbaImage> {
    if frames.is_empty() {
        return Err(anyhow!("no frames to stitch"));
    }
    if frames.len() == 1 {
        return Ok(frames.into_iter().next().unwrap());
    }

    let frame_w = frames[0].width();
    let frame_h = frames[0].height() as usize;

    // Step 1: find scroll offsets and seam rows for each consecutive pair.
    let mut scrolls: Vec<usize> = Vec::new();
    let mut seams: Vec<usize> = Vec::new();

    // Scroll detection dominates the runtime and each pair is independent,
    // so vote in parallel and make the (order-dependent) decisions afterwards.
    let samples = par_map(frames.len(), |i| RowSamples::new(&frames[i]));
    let pair_votes = par_map(frames.len() - 1, |i| {
        scroll_votes(&samples[i], &samples[i + 1], &frames[i], &frames[i + 1])
    });
    drop(samples);

    let bands = static_bands(&frames);
    eprintln!("  stitch: static top={} bottom={}", bands.0, bands.1);

    for i in 0..frames.len() - 1 {
        eprintln!("  stitch: --- frame {} -> {} ---", i + 1, i + 2);

        let scroll = pick_scroll(&pair_votes[i])
            .unwrap_or_else(|| {
                // Fallback: use last good scroll, or frame_h / 4
                let fb = scrolls.last().copied().unwrap_or(frame_h / 4);
                eprintln!("  stitch: fallback scroll={}", fb);
                fb as u32
            }) as usize;

        let seam = find_seam(&frames[i], &frames[i + 1], scroll as u32, bands) as usize;

        scrolls.push(scroll);
        seams.push(seam);
    }

    eprintln!("  stitch: scrolls={:?}", scrolls);
    eprintln!("  stitch: seams={:?}", seams);

    // Step 2: build slices using seam-based cuts.
    // For each pair (frame i, frame i+1) with scroll s and seam r:
    //   - frame i provides rows up to (s + r) in its own coordinates
    //   - frame i+1 starts at row r in its own coordinates

    struct Slice {
        frame: usize,
        start: usize,
        end: usize,
    }

    let first_end = scrolls[0] + seams[0];
    let mut slices: Vec<Slice> = vec![Slice {
        frame: 0,
        start: 0,
        end: first_end.min(frame_h),
    }];

    for i in 0..scrolls.len() {
        let is_last = i == scrolls.len() - 1;
        let start = seams[i];
        let end = if is_last {
            frame_h
        } else {
            (scrolls[i + 1] + seams[i + 1]).min(frame_h)
        };
        slices.push(Slice {
            frame: i + 1,
            start,
            end,
        });
    }

    for sl in &slices {
        eprintln!(
            "  stitch: frame {} rows {}..{} ({} rows)",
            sl.frame + 1,
            sl.start,
            sl.end,
            sl.end - sl.start
        );
    }

    // Step 3: assemble output image.
    let total_h: usize = slices.iter().map(|sl| sl.end - sl.start).sum();
    let mut out = RgbaImage::new(frame_w, total_h as u32);

    let out_stride = frame_w as usize * 4;
    let mut y_out = 0usize;
    for sl in &slices {
        let frame = &frames[sl.frame];
        let src_stride = frame.width() as usize * 4;
        let copy = out_stride.min(src_stride);
        let end = sl.end.min(frame.height() as usize);
        for r in sl.start..end {
            if y_out >= total_h {
                break;
            }
            let src = &frame.as_raw()[r * src_stride..r * src_stride + copy];
            let dst = &mut out.as_mut()[y_out * out_stride..y_out * out_stride + copy];
            dst.copy_from_slice(src);
            y_out += 1;
        }
    }

    eprintln!("  stitch: output {}x{}", frame_w, total_h);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{Rgba, RgbaImage};

    /// Build an image where every row has a unique colour derived from
    /// `(row + offset) % 256`.  This guarantees unambiguous row matching,
    /// which makes scroll detection deterministic in tests.
    fn striped(width: u32, height: u32, offset: u32) -> RgbaImage {
        let mut img = RgbaImage::new(width, height);
        for y in 0..height {
            let v = ((y + offset) % 256) as u8;
            for x in 0..width {
                img.put_pixel(x, y, Rgba([v, 255 - v, v / 2, 255]));
            }
        }
        img
    }

    // ── row_sad helpers ──────────────────────────────────────────────────────

    #[test]
    fn row_sad_identical_rows_is_zero() {
        let img = striped(64, 32, 0);
        assert_eq!(row_sad_full(&img, 0, &img, 0), 0);
        let s = RowSamples::new(&img);
        assert_eq!(sampled_sad_bounded(s.row(5, s.stride), s.row(5, s.stride), u64::MAX), 0);
    }

    #[test]
    fn row_sad_different_rows_is_nonzero() {
        let img = striped(64, 32, 0);
        assert!(row_sad_full(&img, 0, &img, 1) > 0);
        let s = RowSamples::new(&img);
        assert!(sampled_sad_bounded(s.row(0, s.stride), s.row(1, s.stride), u64::MAX) > 0);
    }

    #[test]
    fn sampled_sad_le_full_for_same_rows() {
        // sampling every 4th pixel can only be <= full
        let a = striped(64, 32, 0);
        let b = striped(64, 32, 7);
        let (sa, sb) = (RowSamples::new(&a), RowSamples::new(&b));
        let sampled = sampled_sad_bounded(sa.row(10, sa.stride), sb.row(10, sb.stride), u64::MAX);
        assert!(sampled <= row_sad_full(&a, 10, &b, 10));
    }

    #[test]
    fn sampled_sad_bound_stops_early_but_stays_above_limit() {
        let img = striped(1024, 32, 0);
        let s = RowSamples::new(&img);
        let (r0, r9) = (s.row(0, s.stride), s.row(9, s.stride));
        let full = sampled_sad_bounded(r0, r9, u64::MAX);
        let bounded = sampled_sad_bounded(r0, r9, 10);
        assert!(bounded >= 10 && bounded < full);
    }

    // ── find_scroll_offset ───────────────────────────────────────────────────

    #[test]
    fn scroll_offset_detects_exact_shift() {
        let scroll = 30u32;
        // next is prev shifted up by `scroll` rows
        let prev = striped(64, 100, 0);
        let next = striped(64, 100, scroll);
        assert_eq!(find_scroll_offset(&prev, &next), Some(scroll));
    }

    #[test]
    fn scroll_offset_rejects_image_too_narrow() {
        let narrow = striped(4, 100, 0); // width < 8
        let normal = striped(64, 100, 0);
        assert_eq!(find_scroll_offset(&narrow, &normal), None);
    }

    #[test]
    fn scroll_offset_rejects_image_too_short() {
        let short = striped(64, 10, 0); // height < 32
        assert_eq!(find_scroll_offset(&short, &short), None);
    }

    #[test]
    fn scroll_offset_returns_none_for_identical_frames() {
        // Identical frames → every row matches its counterpart at offset 0,
        // but the condition `py > best_ny` is never true → no votes → None.
        let img = striped(64, 100, 0);
        assert_eq!(find_scroll_offset(&img, &img), None);
    }

    // ── find_seam ────────────────────────────────────────────────────────────

    #[test]
    fn seam_lies_within_middle_80_percent_of_overlap() {
        let scroll = 30u32;
        let height = 100u32;
        let prev = striped(64, height, 0);
        let next = striped(64, height, scroll);

        let seam = find_seam(&prev, &next, scroll, (0, 0));
        let overlap = height - scroll; // 70
        let margin = overlap / 10;     // 7
        assert!(seam >= margin, "seam {seam} below margin {margin}");
        assert!(seam < overlap - margin, "seam {seam} at or above {}", overlap - margin);
    }

    #[test]
    fn seam_returns_zero_when_overlap_too_small() {
        let img = striped(64, 100, 0);
        // scroll = 98 → overlap = 2 < 4
        assert_eq!(find_seam(&img, &img, 98, (0, 0)), 0);
    }

    // ── stitch_frames ────────────────────────────────────────────────────────

    #[test]
    fn stitch_single_frame_passthrough() {
        let img = striped(64, 100, 0);
        let result = stitch_frames(vec![img.clone()]).unwrap();
        assert_eq!(result.dimensions(), img.dimensions());
        assert_eq!(result.get_pixel(32, 50), img.get_pixel(32, 50));
    }

    #[test]
    fn stitch_empty_frames_is_error() {
        assert!(stitch_frames(vec![]).is_err());
    }

    #[test]
    fn stitch_two_frames_height_equals_height_plus_scroll() {
        let scroll = 30u32;
        let height = 100u32;
        let width = 64u32;
        let prev = striped(width, height, 0);
        let next = striped(width, height, scroll);

        let result = stitch_frames(vec![prev, next]).unwrap();

        // Total rows = first_slice (scroll + seam) + second_slice (height - seam)
        //            = scroll + height, regardless of seam position.
        assert_eq!(result.width(), width);
        assert_eq!(result.height(), height + scroll);
    }

    #[test]
    fn stitch_two_frames_pixel_continuity() {
        // The top of the output should come from frame 0 (offset 0) and the
        // bottom should come from frame 1 (offset = scroll), so the colour at
        // any row should equal its y-coordinate modulo 256.
        let scroll = 30u32;
        let height = 100u32;
        let prev = striped(64, height, 0);
        let next = striped(64, height, scroll);

        let result = stitch_frames(vec![prev, next]).unwrap();

        for y in 0..result.height() {
            let expected_v = (y % 256) as u8;
            let pixel = result.get_pixel(0, y);
            assert_eq!(
                pixel[0], expected_v,
                "wrong colour at row {y}: got {} expected {expected_v}",
                pixel[0]
            );
        }
    }

    /// A window with a static header and footer around scrolling content, as in
    /// an app with fixed column headings.  Blank rows appear in all three.
    #[test]
    fn stitch_keeps_static_header_and_footer_once() {
        const W: u32 = 64;
        // Every third row is blank white; the rest are unique.
        fn page(rows: u32, tag: u8) -> RgbaImage {
            RgbaImage::from_fn(W, rows, |x, y| {
                if y % 3 == 0 {
                    Rgba([255, 255, 255, 255])
                } else {
                    Rgba([(y % 251) as u8, (y / 251) as u8 * 40 + (x % 7) as u8, tag, 255])
                }
            })
        }
        let (header, body, footer) = (page(60, 10), page(600, 120), page(24, 230));
        let window = 200;
        let screen = |top: u32| {
            RgbaImage::from_fn(W, 60 + window + 24, |x, y| {
                if y < 60 {
                    *header.get_pixel(x, y)
                } else if y < 60 + window {
                    *body.get_pixel(x, top + y - 60)
                } else {
                    *footer.get_pixel(x, y - 60 - window)
                }
            })
        };

        // Last step is shorter, as when the page reaches its bottom.
        let tops = [0, 50, 100, 150, 200, 250, 300, 350, 400];
        let result = stitch_frames(tops.iter().map(|&t| screen(t)).collect()).unwrap();

        assert_eq!(result.height(), 60 + 600 + 24);
        for (x, y, &px) in result.enumerate_pixels() {
            let want = if y < 60 {
                *header.get_pixel(x, y)
            } else if y < 660 {
                *body.get_pixel(x, y - 60)
            } else {
                *footer.get_pixel(x, y - 660)
            };
            assert_eq!(px, want, "wrong pixel at ({x}, {y})");
        }
    }
}

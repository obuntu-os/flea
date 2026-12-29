// Natural path ordering streams borrowed components and defers the raw-byte tie break.
use super::*;
use std::iter::Peekable;

#[path = "searchfamily.rs"]
mod family;
pub(crate) use family::RankOrder;

#[cfg(test)]
thread_local! {
    static CUT: std::cell::Cell<std::time::Duration> = const { std::cell::Cell::new(std::time::Duration::ZERO) };
    static PATH_COMPARES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn cut_elapsed() -> std::time::Duration {
    CUT.with(std::cell::Cell::get)
}

#[cfg(test)]
pub(crate) fn path_compares() -> usize {
    PATH_COMPARES.with(std::cell::Cell::get)
}

#[cfg(test)]
pub(crate) fn reset_path_compares() {
    PATH_COMPARES.with(|c| c.set(0));
}

const STACK_DEPTH: usize = 32;

#[derive(Clone, Copy)]
enum Chain<'a> {
    Stack(&'a [u32]),
    Deep(u32),
}

// The raw path of one row, yielded byte by byte from the first diverging ancestor without allocating.
#[derive(Clone)]
struct PathBytes<'a> {
    index: &'a Index,
    chain: Chain<'a>,
    leaf: u32,
    remaining: usize,
    bytes: &'a [u8],
    at: usize,
}

impl<'a> PathBytes<'a> {
    fn component(&self, level: usize) -> &'a [u8] {
        match self.chain {
            Chain::Stack(dirs) => self
                .index
                .names
                .get(self.index.blocks.record(dirs[level]).0),
            Chain::Deep(mut parent) => {
                for _ in 0..level {
                    parent = self.index.blocks.record(parent).1;
                }
                self.index.names.get(self.index.blocks.record(parent).0)
            }
        }
    }

    fn from_chain(index: &'a Index, chain: Chain<'a>, remaining: usize, leaf: u32) -> Self {
        let mut iter = Self {
            index,
            chain,
            leaf,
            remaining,
            bytes: &[],
            at: 0,
        };
        iter.bytes = if remaining == 0 {
            index.names.get(leaf)
        } else {
            iter.component(remaining - 1)
        };
        iter
    }

    fn new(index: &'a Index, row: usize) -> Self {
        let row = index.rows[row];
        let row_parent = row.parent();
        let (mut parent, mut remaining) = (row_parent, 0);
        while parent != EMPTY {
            remaining += 1;
            parent = index.blocks.record(parent).1;
        }
        Self::from_chain(index, Chain::Deep(row_parent), remaining, row.name)
    }
}

impl Iterator for PathBytes<'_> {
    type Item = u8;

    fn next(&mut self) -> Option<u8> {
        if let Some(&byte) = self.bytes.get(self.at) {
            self.at += 1;
            return Some(byte);
        }
        if self.remaining == 0 {
            return None;
        }
        self.remaining -= 1;
        self.bytes = if self.remaining == 0 {
            self.index.names.get(self.leaf)
        } else {
            self.component(self.remaining - 1)
        };
        self.at = 0;
        Some(b'/')
    }
}

fn collect_dirs(index: &Index, mut parent: u32, buf: &mut [u32; STACK_DEPTH]) -> Option<usize> {
    let mut len = 0;
    while parent != EMPTY {
        if len == STACK_DEPTH {
            return None;
        }
        buf[len] = parent;
        len += 1;
        parent = index.blocks.record(parent).1;
    }
    Some(len)
}

// One digit run: an iterator at its first significant digit and the significant length, one for an all-zero run.
fn digits<'a>(bytes: &mut Peekable<PathBytes<'a>>) -> (Peekable<PathBytes<'a>>, usize) {
    let mut significant = bytes.clone();
    let mut len = 0;
    while bytes.peek().is_some_and(u8::is_ascii_digit) {
        if *bytes.peek().unwrap() != b'0' || len > 0 {
            if len == 0 {
                significant = bytes.clone();
            }
            len += 1;
        } else {
            significant = bytes.clone();
        }
        bytes.next();
    }
    (significant, len.max(1))
}

// sort::finder_cmp, read from two borrowed paths.
fn natural(a: PathBytes<'_>, b: PathBytes<'_>) -> CmpOrdering {
    let (mut a, mut b) = (a.peekable(), b.peekable());
    loop {
        match (a.peek().copied(), b.peek().copied()) {
            (Some(left), Some(right)) => {
                if left.is_ascii_digit() && right.is_ascii_digit() {
                    let (left, left_len) = digits(&mut a);
                    let (right, right_len) = digits(&mut b);
                    let order = left_len
                        .cmp(&right_len)
                        .then_with(|| left.take(left_len).cmp(right.take(right_len)));
                    if order != CmpOrdering::Equal {
                        return order;
                    }
                } else {
                    let order = left.to_ascii_lowercase().cmp(&right.to_ascii_lowercase());
                    if order != CmpOrdering::Equal {
                        return order;
                    }
                    a.next();
                    b.next();
                }
            }
            (None, None) => return CmpOrdering::Equal,
            (None, Some(_)) => return CmpOrdering::Less,
            (Some(_), None) => return CmpOrdering::Greater,
        }
    }
}

// Same parent or shared ancestor prefix: identical raw bytes ending in '/', so only the diverging tail decides.
fn path_order(index: &Index, a: usize, b: usize) -> CmpOrdering {
    #[cfg(test)]
    PATH_COMPARES.with(|c| c.set(c.get() + 1));
    if a == b {
        return CmpOrdering::Equal;
    }
    let (left, right) = (index.rows[a], index.rows[b]);
    if left.parent() == right.parent() {
        return super::super::sort::name_order(
            index.names.get(left.name),
            index.names.get(right.name),
        );
    }
    let (mut dirs_a, mut dirs_b) = ([0u32; STACK_DEPTH], [0u32; STACK_DEPTH]);
    let (a, b) = match (
        collect_dirs(index, left.parent(), &mut dirs_a),
        collect_dirs(index, right.parent(), &mut dirs_b),
    ) {
        (Some(da), Some(db)) => {
            let mut common = 0;
            while common < da && common < db && dirs_a[da - 1 - common] == dirs_b[db - 1 - common] {
                common += 1;
            }
            (
                PathBytes::from_chain(index, Chain::Stack(&dirs_a[..da]), da - common, left.name),
                PathBytes::from_chain(index, Chain::Stack(&dirs_b[..db]), db - common, right.name),
            )
        }
        _ => (PathBytes::new(index, a), PathBytes::new(index, b)),
    };
    natural(a.clone(), b.clone()).then_with(|| a.cmp(b))
}

// The one rank comparator for answers and rest chunks, so a scrolled window only extends the head's order.
pub(crate) fn rank_cmp(index: &Index, a: &(i32, u32), b: &(i32, u32)) -> CmpOrdering {
    b.0.cmp(&a.0)
        .then_with(|| {
            index
                .path_len(a.1 as usize)
                .cmp(&index.path_len(b.1 as usize))
        })
        .then_with(|| path_order(index, a.1 as usize, b.1 as usize))
}

// The best `window` hits in rank order, the rest unranked; `cmp` orders score descending, then `len` ascending, as `rank_cmp` does.
pub(crate) fn select_head<F, C>(
    hits: &mut Vec<(i32, u32)>,
    window: usize,
    len: F,
    cmp: C,
) -> Vec<(i32, u32)>
where
    F: Fn(&(i32, u32)) -> usize + Sync,
    C: Fn(&(i32, u32), &(i32, u32)) -> CmpOrdering,
{
    #[cfg(test)]
    let cut_started = std::time::Instant::now();
    if window > 0 && window < hits.len() {
        // Rank order is score first, so every row above the window's last score is in the head and every row below it is out.
        let last = hits
            .select_nth_unstable_by(window - 1, |a, b| b.0.cmp(&a.0))
            .1
             .0;
        let above = to_front(&mut hits[..window], |hit| hit.0 > last);
        let tied = window + to_front(&mut hits[window..], |hit| hit.0 == last);
        if tied > window {
            cut_tied(&mut hits[above..tied], window - above, last, &len, &cmp);
        }
    }
    #[cfg(test)]
    CUT.with(|time| time.set(cut_started.elapsed()));
    let rest = split_rest(hits, window);
    hits.sort_by(&cmp);
    debug_assert!(
        hits.windows(2).all(|pair| pair[0].0 >= pair[1].0),
        "select_head needs a score-first cmp"
    );
    rest
}

// Lengths under this are counted one bucket each; longer rows share the last bucket and meet `cmp` there.
const CUT_LENGTHS: usize = 1024;

// The `need` best of rows tied on `score`: one length per row, held in its score slot, and only rows at the cut length meet `cmp`.
fn cut_tied<F, C>(rows: &mut [(i32, u32)], need: usize, score: i32, len: &F, cmp: &C)
where
    F: Fn(&(i32, u32)) -> usize + Sync,
    C: Fn(&(i32, u32), &(i32, u32)) -> CmpOrdering,
{
    let counts = count_lengths(rows, len);
    let (mut cut, mut shorter) = (0, 0);
    while shorter + counts[cut] < need {
        shorter += counts[cut];
        cut += 1;
    }
    let cut = cut as i32;
    let front = to_front(rows, |hit| hit.0 < cut);
    debug_assert_eq!(front, shorter);
    let at_cut = front + to_front(&mut rows[front..], |hit| hit.0 == cut);
    for hit in rows.iter_mut() {
        hit.0 = score;
    }
    if at_cut > need {
        rows[front..at_cut].select_nth_unstable_by(need - front - 1, cmp);
    }
}

// Large ties split path-length reads across the query workers.
const PARALLEL_CUT_AT: usize = 32_768;

#[cfg(test)]
thread_local! {
    pub(crate) static CUT_THREADS_PINNED: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
}

fn cut_threads(rows: usize) -> usize {
    if rows < PARALLEL_CUT_AT {
        return 1;
    }
    #[cfg(test)]
    if let Some(threads) = CUT_THREADS_PINNED.with(std::cell::Cell::get) {
        return threads;
    }
    std::thread::available_parallelism()
        .map_or(1, |n| n.get())
        .clamp(1, searchpool::MAX_WORKERS)
}

// Each row's length goes into its score slot and its count; a length read misses cache, so a large tie splits across threads.
fn count_lengths<F: Fn(&(i32, u32)) -> usize + Sync>(
    rows: &mut [(i32, u32)],
    len: &F,
) -> [usize; CUT_LENGTHS + 1] {
    let count = |rows: &mut [(i32, u32)]| {
        let mut counts = [0usize; CUT_LENGTHS + 1];
        for hit in rows.iter_mut() {
            let length = len(hit).min(CUT_LENGTHS);
            hit.0 = length as i32;
            counts[length] += 1;
        }
        counts
    };
    let threads = cut_threads(rows.len());
    if threads == 1 {
        return count(rows);
    }
    let chunk = rows.len().div_ceil(threads);
    searchpool::run(rows.chunks_mut(chunk).map(|rows| move || count(rows)))
        .into_iter()
        .fold([0usize; CUT_LENGTHS + 1], |mut all, part| {
            for (sum, count) in all.iter_mut().zip(part) {
                *sum += count;
            }
            all
        })
}

// The head moves to the end, so the rest keeps its storage and only the window is copied out.
fn split_rest(hits: &mut Vec<(i32, u32)>, window: usize) -> Vec<(i32, u32)> {
    let window = window.min(hits.len());
    let kept = hits.len() - window;
    if kept <= window {
        return hits.split_off(window);
    }
    for at in 0..window {
        hits.swap(at, kept + at);
    }
    let head = hits.split_off(kept);
    std::mem::replace(hits, head)
}

// Moves the rows `keep` accepts to the front, in place, and returns how many there are.
fn to_front(rows: &mut [(i32, u32)], keep: impl Fn(&(i32, u32)) -> bool) -> usize {
    let mut kept = 0;
    for at in 0..rows.len() {
        if keep(&rows[at]) {
            rows.swap(kept, at);
            kept += 1;
        }
    }
    kept
}

#[cfg(test)]
#[path = "searchorder_tests.rs"]
mod tests;

//! Splitting work over threads.

use crate::error::{Result, msg};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};

/// More than this does not help file system work.
const MAX: usize = 8;

/// How many threads to use for bulk work.
pub fn count() -> usize {
    static COUNT: OnceLock<usize> = OnceLock::new();
    *COUNT.get_or_init(|| cpus().clamp(1, MAX))
}

/// CPUs this process may run on. `available_parallelism` also reads the cgroup
/// files on Linux, which costs more than a hook wants to spend.
#[cfg(target_os = "linux")]
fn cpus() -> usize {
    rustix::thread::sched_getaffinity(None).map_or(1, |set| set.count() as usize)
}

#[cfg(not(target_os = "linux"))]
fn cpus() -> usize {
    std::thread::available_parallelism().map_or(1, |n| n.get())
}

/// Applies `work` to every item and returns the results in order. A thread is
/// only started per `grain` items, so small inputs stay on this one. Each thread
/// makes its own state with `init` and hands it to `finish` at the end.
pub fn map_with<T: Sync, S, R: Send>(
    items: &[T],
    grain: usize,
    init: impl Fn() -> Result<S> + Sync,
    work: impl Fn(&mut S, &T) -> R + Sync,
    finish: impl Fn(S) -> Result<()> + Sync,
) -> Result<Vec<R>> {
    let threads = count().min(items.len().div_ceil(grain.max(1)));
    if threads <= 1 {
        let mut state = init()?;
        let out = items.iter().map(|item| work(&mut state, item)).collect();
        finish(state)?;
        return Ok(out);
    }
    let batch = (items.len() / (threads * 8)).clamp(1, 64);
    let next = AtomicUsize::new(0);
    let run = || -> Result<Vec<(usize, Vec<R>)>> {
        let mut state = init()?;
        let mut parts = Vec::new();
        loop {
            let start = next.fetch_add(batch, Ordering::Relaxed);
            let Some(part) = items.get(start..items.len().min(start + batch)) else {
                break;
            };
            if part.is_empty() {
                break;
            }
            parts.push((start, part.iter().map(|i| work(&mut state, i)).collect()));
        }
        finish(state)?;
        Ok(parts)
    };
    let mut parts = std::thread::scope(|scope| {
        let others: Vec<_> = (1..threads).map(|_| scope.spawn(run)).collect();
        let mut parts = run()?;
        for other in others {
            parts.extend(other.join().map_err(|_| msg("a worker thread failed"))??);
        }
        Ok::<_, crate::AppError>(parts)
    })?;
    parts.sort_unstable_by_key(|(start, _)| *start);
    Ok(parts.into_iter().flat_map(|(_, part)| part).collect())
}

/// `map_with` for work that needs no state.
pub fn map<T: Sync, R: Send>(
    items: &[T],
    grain: usize,
    work: impl Fn(&T) -> R + Sync,
) -> Result<Vec<R>> {
    map_with(items, grain, || Ok(()), |(), item| work(item), |()| Ok(()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_the_order() {
        for n in [0, 1, 7, 100, 5000] {
            let items: Vec<usize> = (0..n).collect();
            let doubled = map(&items, 3, |i| i * 2).unwrap();
            assert_eq!(doubled, items.iter().map(|i| i * 2).collect::<Vec<_>>());
        }
        assert!(map_with(&[1], 1, || Ok(()), |_, _| (), |_| Err(msg("x"))).is_err());
    }
}

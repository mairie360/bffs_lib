//! Parallel upstream calls: independent calls start together, with a bound on how many are in flight so a
//! long list does not flood an API.

use std::future::Future;

use futures_util::stream::{self, StreamExt, TryStreamExt};
use futures_util::TryFutureExt;

/// Default number of calls in flight.
pub const DEFAULT_CONCURRENCY: usize = 5;

/// `try_join_all` over `items` with at most `limit` calls of `task` in flight; results keep the order of `items`. The
/// first failure to happen ends the call, without waiting for the calls still running (they are dropped).
///
/// # Errors
/// The first failure of `task`.
pub async fn map_with_concurrency<T, R, E, F, Fut>(
    items: Vec<T>,
    limit: usize,
    task: F,
) -> Result<Vec<R>, E>
where
    F: FnMut(T) -> Fut,
    Fut: Future<Output = Result<R, E>>,
{
    let mut task = task;
    // Completion order, so the first failure ends the call at once even while earlier items are still running.
    let mut indexed: Vec<(usize, R)> = stream::iter(items.into_iter().enumerate())
        .map(|(index, item)| task(item).map_ok(move |result| (index, result)))
        .buffer_unordered(limit.max(1))
        .try_collect()
        .await?;
    indexed.sort_unstable_by_key(|(index, _)| *index);
    Ok(indexed.into_iter().map(|(_, result)| result).collect())
}

/// Reading of an offset-paginated list.
pub struct OffsetPages<F, S, N> {
    /// Reads the page starting at `offset`.
    pub fetch_page: F,
    /// Number of items the page holds.
    pub served: S,
    /// Total number of items, as the page reports it.
    pub total: N,
    /// Pages read at the same time after the first one.
    pub concurrency: usize,
    /// Most pages read, first one included.
    pub max_pages: usize,
}

/// Every page of an offset-paginated list: the first page gives the total and the page size, the others are then read
/// in parallel. A page bringing no item ends the list there.
///
/// # Errors
/// The first failed page.
pub async fn read_offset_pages<P, E, F, Fut, S, N>(
    options: OffsetPages<F, S, N>,
) -> Result<Vec<P>, E>
where
    F: Fn(usize) -> Fut,
    Fut: Future<Output = Result<P, E>>,
    S: Fn(&P) -> usize,
    N: Fn(&P) -> usize,
{
    let first = (options.fetch_page)(0).await?;
    let size = (options.served)(&first);
    let total = (options.total)(&first);
    if size == 0 || size >= total {
        return Ok(vec![first]);
    }
    let offsets: Vec<usize> = (1..options.max_pages.max(1))
        .map(|page| page * size)
        .take_while(|offset| *offset < total)
        .collect();
    let rest = map_with_concurrency(offsets, options.concurrency, |offset| {
        (options.fetch_page)(offset)
    })
    .await?;
    let mut pages = vec![first];
    for page in rest {
        if (options.served)(&page) == 0 {
            break;
        }
        pages.push(page);
    }
    Ok(pages)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[actix_rt::test]
    async fn bounds_the_calls_in_flight_and_keeps_the_order() {
        let in_flight = AtomicUsize::new(0);
        let peak = AtomicUsize::new(0);
        let results: Result<Vec<usize>, ()> = map_with_concurrency((0..10).collect(), 3, |item| {
            let (in_flight, peak) = (&in_flight, &peak);
            async move {
                let now = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                peak.fetch_max(now, Ordering::SeqCst);
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                in_flight.fetch_sub(1, Ordering::SeqCst);
                Ok(item * 2)
            }
        })
        .await;
        assert_eq!(results.unwrap(), (0..10).map(|i| i * 2).collect::<Vec<_>>());
        assert!(peak.load(Ordering::SeqCst) <= 3);
        let failed: Result<Vec<u8>, &str> =
            map_with_concurrency(vec![1, 2], 2, |item| async move {
                if item == 2 {
                    Err("boom")
                } else {
                    Ok(item)
                }
            })
            .await;
        assert_eq!(failed.unwrap_err(), "boom");
    }

    #[actix_rt::test]
    async fn reads_every_page() {
        let pages: Result<Vec<Vec<usize>>, ()> = read_offset_pages(OffsetPages {
            fetch_page: |offset: usize| async move {
                Ok((offset..(offset + 2).min(5)).collect::<Vec<_>>())
            },
            served: |page: &Vec<usize>| page.len(),
            total: |_: &Vec<usize>| 5,
            concurrency: 2,
            max_pages: 100,
        })
        .await;
        assert_eq!(pages.unwrap(), vec![vec![0, 1], vec![2, 3], vec![4]]);
        let single: Result<Vec<Vec<usize>>, ()> = read_offset_pages(OffsetPages {
            fetch_page: |_| async { Ok(vec![1]) },
            served: |page: &Vec<usize>| page.len(),
            total: |_: &Vec<usize>| 1,
            concurrency: 2,
            max_pages: 100,
        })
        .await;
        assert_eq!(single.unwrap().len(), 1);
    }

    #[actix_rt::test]
    async fn mair_1236_first_failure_ends_the_call_without_waiting_for_earlier_items() {
        let failed: Result<Result<Vec<u8>, &str>, _> = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            map_with_concurrency(vec![0, 1], 2, |item| async move {
                if item == 0 {
                    std::future::pending::<()>().await;
                }
                Err("boom")
            }),
        )
        .await;
        assert_eq!(
            failed.expect("the failure ends the call").unwrap_err(),
            "boom"
        );
    }
}

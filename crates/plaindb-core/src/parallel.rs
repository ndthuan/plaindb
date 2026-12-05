use std::num::NonZero;

const PARALLEL_FROM: usize = 64;
const MOST_WORKERS: usize = 8;

pub(crate) fn map<T: Sync, U: Send>(items: &[T], work: impl Fn(&T) -> U + Sync) -> Vec<U> {
    if items.len() < PARALLEL_FROM {
        return items.iter().map(work).collect();
    }
    let workers = std::thread::available_parallelism()
        .map_or(1, NonZero::get)
        .clamp(2, MOST_WORKERS);
    let share = items.len().div_ceil(workers);
    let work = &work;
    let done = std::thread::scope(|scope| {
        let handles: Vec<_> = items
            .chunks(share)
            .map(|part| scope.spawn(move || part.iter().map(work).collect::<Vec<_>>()))
            .collect();
        handles
            .into_iter()
            .flat_map(|handle| {
                handle
                    .join()
                    .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
            })
            .collect()
    });
    crate::hooks::parallel_items(items.len());
    done
}

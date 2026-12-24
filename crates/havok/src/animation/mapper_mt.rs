use crate::animation::clip::AnimationClip;
use rayon::prelude::*;

pub type RetargetFn = Box<dyn Fn(&AnimationClip) -> AnimationClip + Send + Sync>;

/// Runs in parallel and keeps input order. A panicking mapper panics the batch, so mappers should report soft errors in their result.
pub fn retarget_batch<T: Sync, R: Send>(clips: &[T], mapper: impl Fn(&T) -> R + Sync + Send) -> Vec<R> {
    clips.par_iter().map(mapper).collect()
}

/// Returns `(source_index, retargeted_clip)` pairs sorted by `source_index`.
pub fn retarget_batch_indexed(
    clips: &[(usize, AnimationClip)],
    mapper: &RetargetFn,
) -> Vec<(usize, AnimationClip)> {
    let mut results: Vec<(usize, AnimationClip)> = clips
        .par_iter()
        .map(|(idx, clip)| (*idx, mapper(clip)))
        .collect();
    results.sort_by_key(|(idx, _)| *idx);
    results
}

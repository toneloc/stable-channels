use super::features::features;
include!(concat!(env!("OUT_DIR"), "/stan_model.rs"));

/// Sum learned unigram and bigram scores. An unfamiliar or ambiguous query
/// should get a clarification rather than the closest available action.
pub(super) fn classify(text: &str) -> Option<&'static str> {
    let mut scores = [0_i32; LABELS.len()];
    for feature in features(text) {
        if let Ok(row) = MODEL.binary_search_by_key(&feature.as_str(), |(term, _)| *term) {
            for (score, weight) in scores.iter_mut().zip(MODEL[row].1) {
                *score += i32::from(weight);
            }
        }
    }
    let (best, &top) = scores.iter().enumerate().max_by_key(|(_, score)| **score)?;
    scores[best] = i32::MIN;
    let runner_up = scores.iter().max()?;
    (top >= 410 && top - runner_up >= 135).then_some(LABELS[best])
}

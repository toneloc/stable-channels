// The build-time trainer and the mobile classifier must tokenize identically.
pub fn features(text: &str) -> Vec<String> {
    let lower = text
        .to_ascii_lowercase()
        .replace('’', "'")
        .replace("what's", "what is");
    let words: Vec<_> = lower
        .split(|c: char| !c.is_ascii_alphabetic())
        .filter(|word| !word.is_empty() && word.len() < 25)
        .filter(|word| {
            !matches!(
                *word,
                "stan"
                    | "please"
                    | "a"
                    | "the"
                    | "an"
                    | "my"
                    | "me"
                    | "i"
                    | "you"
                    | "could"
                    | "would"
            )
        })
        .collect();
    let mut output: Vec<String> = words.iter().map(|word| word.to_string()).collect();
    for pair in words.windows(2) {
        output.push(pair.join(" "));
    }
    output.sort_unstable();
    output.dedup();
    output
}

//! Fit a small multinomial logistic regression on the wallet's English examples.
//! The two mobile clients ship only the quantized model, with no training runtime.
#[path = "src/stan/features.rs"]
mod features;

use std::collections::BTreeMap;
use std::fmt::Write;
use std::{env, fs, path::PathBuf};

// Mobile build scripts provide the static libraries. Host tool and plain
// Cargo builds still work without model downloads or an NDK.
fn link_stan() {
    println!("cargo:rustc-check-cfg=cfg(stan_llm)");
    println!("cargo:rerun-if-env-changed=STAN_LLAMA_LIB_DIR");
    let Some(directory) = env::var_os("STAN_LLAMA_LIB_DIR").map(PathBuf::from) else {
        return;
    };
    println!("cargo:rustc-cfg=stan_llm");
    println!("cargo:rustc-link-search=native={}", directory.display());
    for name in ["stan_runtime", "llama", "ggml", "ggml-cpu", "ggml-base"] {
        let archive = directory.join(format!("lib{name}.a"));
        println!("cargo:rerun-if-changed={}", archive.display());
        println!("cargo:rustc-link-lib=static={name}");
    }
    match env::var("CARGO_CFG_TARGET_OS").unwrap().as_str() {
        "android" => {
            for lib in ["c++_static", "c++abi", "unwind", "log", "android", "atomic"] {
                println!("cargo:rustc-link-arg=-l{lib}");
            }
            println!("cargo:rustc-link-arg=-Wl,--exclude-libs,ALL");
        }
        "ios" | "macos" => {
            println!("cargo:rustc-link-lib=c++");
            println!("cargo:rustc-link-lib=framework=Accelerate");
        }
        _ => println!("cargo:rustc-link-lib=stdc++"),
    }
}

fn main() {
    link_stan();
    println!("cargo:rerun-if-changed=src/stan/english.txt");
    println!("cargo:rerun-if-changed=src/stan/features.rs");
    println!("cargo:rerun-if-changed=build.rs");
    let mut labels = Vec::new();
    let mut examples = Vec::new();
    let mut vocabulary = BTreeMap::new();
    for line in include_str!("src/stan/english.txt")
        .lines()
        .filter(|s| !s.is_empty())
    {
        let (label, phrases) = line.split_once(':').expect("label:examples");
        assert!(!labels.contains(&label));
        for phrase in phrases.split('|') {
            let mut indices = Vec::new();
            for feature in features::features(phrase) {
                let index = vocabulary.len();
                indices.push(*vocabulary.entry(feature).or_insert(index));
            }
            assert!(!indices.is_empty());
            examples.push((labels.len(), indices));
        }
        labels.push(label);
    }

    let mut weights = vec![vec![0.0_f64; labels.len()]; vocabulary.len()];
    // Full-batch cross-entropy with L2 regularization. Stable example order on every host.
    for _ in 0..100 {
        let mut gradient = vec![vec![0.0; labels.len()]; vocabulary.len()];
        for (target, indices) in &examples {
            let mut scores = vec![0.0_f64; labels.len()];
            for &index in indices {
                for (score, weight) in scores.iter_mut().zip(&weights[index]) {
                    *score += weight;
                }
            }
            let sum: f64 = scores.iter().map(|s| s.exp()).sum();
            for (class, score) in scores.iter().enumerate() {
                let residual = f64::from(class == *target) - score.exp() / sum;
                for &index in indices {
                    gradient[index][class] += residual;
                }
            }
        }
        for (row, delta) in weights.iter_mut().zip(gradient) {
            for (weight, step) in row.iter_mut().zip(delta) {
                *weight += 0.12 * (step - 0.035 * *weight);
            }
        }
    }

    let mut model = format!("const LABELS: &[&str] = &{labels:?};\n");
    model.push_str("static MODEL: &[(&str, [i16; LABELS.len()])] = &[\n");
    for (term, index) in vocabulary {
        let row: Vec<i16> = weights[index]
            .iter()
            .map(|w| (w * 256.0).round() as i16)
            .collect();
        writeln!(model, "({term:?}, {row:?}),").unwrap();
    }
    model.push_str("];\n");
    fs::write(
        PathBuf::from(env::var_os("OUT_DIR").unwrap()).join("stan_model.rs"),
        model,
    )
    .unwrap();
}

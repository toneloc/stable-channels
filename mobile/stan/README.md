# Stan's offline language model

Stan uses [SmolLM2-135M-Instruct](https://huggingface.co/HuggingFaceTB/SmolLM2-135M-Instruct), the 91,893,088-byte [Q4_0 GGUF](https://huggingface.co/bartowski/SmolLM2-135M-Instruct-GGUF), and a CPU build of [llama.cpp b5046](https://github.com/ggml-org/llama.cpp/tree/b5046). The weights are pre-trained. Changing the wallet's English examples retrains the small intent classifier only.

## Building from the repository root

The mobile scripts need Python 3, curl, tar, CMake 3.20 or newer and Ninja alongside the existing Rust and platform toolchains. If the last two tools are missing, one way to set them up is

```sh
python3 -m venv target/stan/tools
target/stan/tools/bin/python -m pip install cmake==3.31.6 ninja==1.11.1.4
export PATH="$PWD/target/stan/tools/bin:$PATH"
```

Run `mobile/force-close/build-ios.sh` before building the iOS project or `mobile/force-close/build-android.sh` before building the Android project. Build one platform at a time. The scripts use [prepare.py](prepare.py) to check or download pinned assets and compile the runtime for each target. The first build needs access to Hugging Face and GitHub. Subsequent builds reuse local files. To stage only the model and notices when restoring a prebuilt framework, run `python3 mobile/stan/prepare.py resources`.

The iOS bundle includes the model as a file. Android copies its verified asset to versioned private storage on first use for memory mapping, requiring an additional 92 MB of free space. Both apps can answer from the bundled data in airplane mode. Wallet network functions still have their normal connectivity requirements.

## How it works

- [The wallet router](../force-close/src/stan/mod.rs) handles commands, calculations, status and exact product rules. The LLM cannot construct a native action. Generated responses are labeled **On-device AI**.
- On eligible questions, [language.rs](../force-close/src/stan/language.rs) requests the model path from the native app. It constructs a prompt from the question and at most one [reference passage](../force-close/src/stan/lessons.tsv). A follow-up can reuse a public topic identifier. The model receives no separate history, balances, contacts or payment destinations. Anything typed into a prompt can still be part of the question.
- Each reference row contains a topic, matching phrases separated by vertical bars, an optional response prefix and the passage, separated by tabs. Put specific terms before broad ones. Keep amounts, live data and payment decisions in wallet code.
- Inference is local, single-flight and bounded to 512 context tokens, 96 new tokens and a 12-second decode deadline. A cancelled request can finish in native code. The client discards the result after cancellation. The UI shows a short answer or the built-in fallback. Checks on generated text reduce mistakes but do not verify every claim.

## Testing

Plain Cargo tests work without a model. To also exercise real native inference on the host, use

```sh
python3 mobile/stan/prepare.py host
STAN_LLAMA_LIB_DIR="$PWD/target/stan/host/lib" cargo test --locked -p sc-force-close
```

For an end-to-end check, tap “What is proof of work in Bitcoin?” in Stan with internet disabled. Verify the generated label, try “Can you explain that more simply?”, then check that “Send $20” opens only the usual review flow. No transaction is needed.

To exercise the offline wallet UI in a Debug iOS simulator build, launch with `-SimulateOffline` and continue to Home. This makes the app’s reachability monitor report offline for one launch. It leaves system networking unchanged and does not block other network requests. Relaunch normally to resume wallet sync.

When changing model builds, update the pinned artifact and hash in [prepare.py](prepare.py), the digest in [StanStore.kt](../../android/app/src/main/java/com/stablechannels/app/services/StanStore.kt), the size check and prompt format in [language.rs](../force-close/src/stan/language.rs), and the bundled notices.

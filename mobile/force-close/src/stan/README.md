# Stan on mobile

Stan recognizes English wallet intents locally. The shared Rust code selects an explanation, queries a wallet snapshot, or returns a draft for the native app to review. It cannot sign a payment or execute a trade. For conversational answers and Bitcoin explanations see the [on-device LLM](../../../stan/README.md).

## Updating an answer

- Use the [Stable Channels FAQ](https://stablechannels.com/#faq) for topics and vocabulary. Write the answer in `help.rs`. Check amounts, timing and app behavior against the current mobile and provider code. The website is never fetched by Stan.
- For example, distinguish a phone without internet from an app in the background with push notifications. Also distinguish a question about connectivity from checking whether this particular wallet is connected.
- For policy values, compare the project [overview](../../../../README.md) with the mobile [limits and timing](../../../../android/app/src/main/java/com/stablechannels/app/util/Constants.kt) and [channel settings](../../../../ios/StableChannels/StableChannels/Features/Settings/Sections/ChannelSettingsView.swift). Check behavior with stabilization disabled.
- Use `history.rs` and `wallet.rs` for the user's amounts and dates. Keep product examples and live wallet data separate.

## Improving recognition

1. Add short phrases and conversational examples to the matching line of `english.txt`. Each line has a unique intent name, a colon and examples separated by vertical bars. Use synthetic data. Include similar wording for neighboring intents such as “what do conversions cost?” and “what did I pay in fees?”.
2. For a new topic, add its response and routing. Exercise the full request with a prior conversation, an offline wallet and a missing payment history. Check that informational questions cannot start a transaction.
3. From the repository root run `cargo test --locked -p sc-force-close`. Cargo runs [the trainer](../../build.rs) when the examples or shared tokenizer change. It fits multinomial logistic regression over single words and word pairs, then stores quantized weights in the binary.
4. Use fresh questions to measure recognition **before** reviewing misses. Check the final reply, action, destination and date range separately. `regression.tsv` contains known cases reviewed during development. It is used only by tests. Performance on it does not estimate accuracy on new questions.
5. Run `mobile/force-close/build-ios.sh` and `mobile/force-close/build-android.sh`, then rebuild each client. Both apps use the same model and answers, with no runtime model download. The first build fetches the pinned weights.

// Minimal, CPU-only llama.cpp bridge. The model is packaged by prepare.py.
// No prompt logging, chat state, tools or network access.
#include "llama.h"

#include <chrono>
#include <cstring>
#include <memory>
#include <mutex>
#include <string>
#include <vector>

namespace {
using Clock = std::chrono::steady_clock;
bool timed_out(void *data) {
    return Clock::now() >= *static_cast<const Clock::time_point *>(data);
}

std::string complete(const char *path, const char *prompt) {
    // Keep at most one model in memory. Avoid queuing behind a cancelled UI task.
    static std::mutex inference;
    std::unique_lock<std::mutex> lock(inference, std::try_to_lock);
    if (!lock) return {};
    static std::once_flag init;
    std::call_once(init, [] {
        llama_log_set([](ggml_log_level, const char *, void *) {}, nullptr);
        llama_backend_init();
    });
    auto deadline = Clock::now() + std::chrono::seconds(12);
    auto mp = llama_model_default_params();
    mp.n_gpu_layers = 0;
    mp.use_mmap = true;
    std::unique_ptr<llama_model, decltype(&llama_model_free)> model(
        llama_model_load_from_file(path, mp), llama_model_free);
    if (!model) return {};

    constexpr int context = 512;
    constexpr int max_reply = 96;
    auto vocab = llama_model_get_vocab(model.get());
    std::vector<llama_token> tokens(context - max_reply);
    int n = llama_tokenize(vocab, prompt, std::strlen(prompt), tokens.data(), tokens.size(), false, true);
    if (n <= 0) return {};
    auto cp = llama_context_default_params();
    cp.n_ctx = context;
    cp.n_batch = context;
    cp.n_ubatch = 128;
#ifdef __ANDROID__
    // ggml worker barriers can starve under Android CPU scheduling limits.
    // One worker also leaves cores available for the wallet and UI.
    cp.n_threads = cp.n_threads_batch = 1;
#else
    cp.n_threads = cp.n_threads_batch = 3;
#endif
    cp.no_perf = true;
    std::unique_ptr<llama_context, decltype(&llama_free)> ctx(
        llama_init_from_model(model.get(), cp), llama_free);
    if (!ctx) return {};
    llama_set_abort_callback(ctx.get(), timed_out, &deadline);
    std::unique_ptr<llama_sampler, decltype(&llama_sampler_free)> sampler(
        llama_sampler_init_greedy(), llama_sampler_free);
    if (!sampler) return {};

    std::string result;
    auto batch = llama_batch_get_one(tokens.data(), n);
    llama_token token;
    for (int i = 0; i < max_reply; ++i) {
        if (timed_out(&deadline) || llama_decode(ctx.get(), batch) != 0) return {};
        token = llama_sampler_sample(sampler.get(), ctx.get(), -1);
        if (llama_vocab_is_eog(vocab, token)) break;
        char piece[256];
        int size = llama_token_to_piece(vocab, token, piece, sizeof(piece), 0, false);
        if (size <= 0) return {};
        result.append(piece, size);
        // The UI presents one sentence. Read past the punctuation only
        // far enough to catch a closing quote in the following token.
        auto end = result.find_first_of(".!?");
        if (result.find('\n') != std::string::npos ||
            (end != std::string::npos && end + 1 < result.size())) break;
        batch = llama_batch_get_one(&token, 1);
    }
    return result;
}
} // namespace

extern "C" size_t stan_generate(const char *path, const char *prompt, char *output, size_t capacity) noexcept {
    try {
        auto text = complete(path, prompt);
        if (text.empty() || text.size() > capacity) return 0;
        std::memcpy(output, text.data(), text.size());
        return text.size();
    } catch (...) {
        return 0;
    }
}

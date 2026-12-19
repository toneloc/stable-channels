"""Build-only downloads. Mobile inference never opens a network connection."""
import argparse
import hashlib
import os
from pathlib import Path
import shutil
import subprocess
import tempfile

HERE = Path(__file__).resolve().parent
BUILD = HERE.parents[1] / "target" / "stan"
MODEL = HERE / "resources" / "stan.gguf"
MODEL_URL = (
    "https://huggingface.co/bartowski/SmolLM2-135M-Instruct-GGUF/resolve/"
    "09816acd5d99df7be770d85ea30822623dab342c/SmolLM2-135M-Instruct-Q4_0.gguf"
)
MODEL_SHA = "bcc3af2849ad6095af57e9b5cd43775256efdc66e306acb529172f92d0c04b03"
TAG = "b5046"
LLAMA_URL = "https://codeload.github.com/ggml-org/llama.cpp/tar.gz/refs/tags/" + TAG
LLAMA_SHA = "694c69e7975a5950797e068d896c1fbafc45269c03164a64ae49754273eb5e4d"


def sha256(path):
    digest = hashlib.sha256()
    with path.open("rb") as file:
        for block in iter(lambda: file.read(1024 * 1024), b""):
            digest.update(block)
    return digest.hexdigest()


def fetch(path, url, expected):
    if path.is_file() and sha256(path) == expected:
        return
    path.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=path.parent) as tmp:
        download = Path(tmp) / "download"
        subprocess.run(["curl", "--proto", "=https", "--proto-redir", "=https", "-fLsS",
                        "--retry", "3", "-o", download, url], check=True)
        if sha256(download) != expected:
            raise SystemExit(f"Checksum mismatch for {path.name}")
        download.replace(path)


def build(target, *options):
    source = BUILD / ("llama.cpp-" + TAG)
    if not source.is_dir():
        archive = BUILD / (source.name + ".tar.gz")
        fetch(archive, LLAMA_URL, LLAMA_SHA)
        with tempfile.TemporaryDirectory(dir=BUILD) as tmp:
            subprocess.run(["tar", "xzf", archive, "-C", tmp], check=True)
            (Path(tmp) / source.name).rename(source)
    output = BUILD / target
    subprocess.run(["cmake", "-G", "Ninja", "-S", HERE, "-B", output,
                    "-DLLAMA_SOURCE=" + str(source), "-DCMAKE_BUILD_TYPE=Release", *options], check=True)
    subprocess.run(["cmake", "--build", output, "--target", "stan_runtime",
                    "--parallel", os.getenv("CMAKE_BUILD_PARALLEL_LEVEL", "4")], check=True)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("platform", choices=["resources", "ios", "android", "host"])
    args = parser.parse_args()
    fetch(MODEL, MODEL_URL, MODEL_SHA)
    for notice in (HERE / "notices").glob("*.txt"):
        shutil.copyfile(notice, MODEL.parent / notice.name)
    if args.platform == "resources":
        return
    if not shutil.which("cmake") or not shutil.which("ninja"):
        raise SystemExit("Stan needs cmake and ninja on PATH. See mobile/stan/README.md.")
    if args.platform == "ios":
        for target, sdk, arch in [
            ("aarch64-apple-ios-sim", "iphonesimulator", "arm64"),
            ("aarch64-apple-ios", "iphoneos", "arm64"),
            ("x86_64-apple-ios", "iphonesimulator", "x86_64"),
        ]:
            build(target, "-DCMAKE_SYSTEM_NAME=iOS", "-DCMAKE_OSX_SYSROOT=" + sdk,
                  "-DCMAKE_OSX_ARCHITECTURES=" + arch, "-DCMAKE_OSX_DEPLOYMENT_TARGET=17.0")
    elif args.platform == "android":
        toolchain = Path(os.environ["ANDROID_NDK_ROOT"]) / "build/cmake/android.toolchain.cmake"
        for target, abi in [
            ("aarch64-linux-android", "arm64-v8a"),
            ("armv7-linux-androideabi", "armeabi-v7a"),
            ("x86_64-linux-android", "x86_64"),
        ]:
            build(target, "-DCMAKE_TOOLCHAIN_FILE=" + str(toolchain),
                  "-DANDROID_PLATFORM=android-26", "-DANDROID_ABI=" + abi,
                  "-DANDROID_STL=c++_static", "-DANDROID_SUPPORT_FLEXIBLE_PAGE_SIZES=ON")
    else:
        build("host")


if __name__ == "__main__":
    main()

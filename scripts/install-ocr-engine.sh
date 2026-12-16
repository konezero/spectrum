#!/bin/sh
# Install the optional PP-OCRv5 OCR engine that Spectrum uses for secret masking
# (crates/spectrum-observe/src/ppocr). Opt-in: nothing changes without --apply, and
# Spectrum uses the engine only when this directory exists (or SPECTRUM_OCR_ENGINE
# names one).
#
# What it puts in --dest (default ${XDG_DATA_HOME:-~/.local/share}/universe-spectrum/ocr-engine):
# - libonnxruntime.so: ONNX Runtime 1.24.4 (CPU EP), MIT, from Microsoft's GitHub
#   release onnxruntime-linux-<arch>-1.24.4.tgz (SHA-256 pinned below, as GitHub
#   reports it), with its LICENSE and ThirdPartyNotices.txt.
# - ch_PP-OCRv5_det_mobile.onnx, korean_PP-OCRv5_rec_mobile.onnx: PaddleOCR PP-OCRv5
#   models, Apache-2.0, as RapidOCR 3.10.0 publishes them on ModelScope (SHA-256 pinned
#   below and again in the product).
#
# --source DIR: take files already downloaded (the .tgz and/or the .onnx files); they are
#   checked against the same hashes. Missing ones are downloaded.
# --ort-library PATH: copy this libonnxruntime.so instead. Not hash-pinned; Spectrum still
#   checks its version (1.21 to 1.30) when loading it.
set -eu

DEST="${XDG_DATA_HOME:-$HOME/.local/share}/universe-spectrum/ocr-engine"
SOURCE=""
ORT_LIBRARY=""
APPLY=0
while [ $# -gt 0 ]; do
    case "$1" in
        --dest) DEST="$2"; shift 2 ;;
        --source) SOURCE="$2"; shift 2 ;;
        --ort-library) ORT_LIBRARY="$2"; shift 2 ;;
        --apply) APPLY=1; shift ;;
        *) echo "usage: $0 [--dest DIR] [--source DIR] [--ort-library PATH] [--apply]" >&2; exit 2 ;;
    esac
done

case "$(uname -m)" in
    x86_64) ARCH=x64; ORT_SHA256=3a211fbea252c1e66290658f1b735b772056149f28321e71c308942cdb54b747 ;;
    aarch64) ARCH=aarch64; ORT_SHA256=866109a9248d057671a039b9d725be4bd86888e3754140e6701ec621be9d4d7e ;;
    *) echo "unsupported architecture $(uname -m)" >&2; exit 1 ;;
esac
ORT_NAME="onnxruntime-linux-$ARCH-1.24.4"
ORT_URL="https://github.com/microsoft/onnxruntime/releases/download/v1.24.4/$ORT_NAME.tgz"
MODEL_BASE="https://www.modelscope.cn/models/RapidAI/RapidOCR/resolve/v3.10.0/onnx/PP-OCRv5"
DET=ch_PP-OCRv5_det_mobile.onnx
DET_SHA256=4d97c44a20d30a81aad087d6a396b08f786c4635742afc391f6621f5c6ae78ae
REC=korean_PP-OCRv5_rec_mobile.onnx
REC_SHA256=cd6e2ea50f6943ca7271eb8c56a877a5a90720b7047fe9c41a2e541a25773c9b

from() { # name url -> what would be used
    if [ -n "$SOURCE" ] && [ -f "$SOURCE/$1" ]; then echo "copy $SOURCE/$1"; else echo "download $2"; fi
}
echo "Destination: $DEST"
if [ -n "$ORT_LIBRARY" ]; then
    echo "  libonnxruntime.so: copy $ORT_LIBRARY (not hash-pinned; version checked at load)"
else
    echo "  libonnxruntime.so: $(from "$ORT_NAME.tgz" "$ORT_URL") (SHA-256 $ORT_SHA256)"
fi
echo "  $DET: $(from "$DET" "$MODEL_BASE/det/$DET") (SHA-256 $DET_SHA256)"
echo "  $REC: $(from "$REC" "$MODEL_BASE/rec/$REC") (SHA-256 $REC_SHA256)"
if [ "$APPLY" -ne 1 ]; then echo "Nothing changed. Run again with --apply to install."; exit 0; fi

WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT
checked() { # name url sha256 -> path of a verified copy
    if [ -n "$SOURCE" ] && [ -f "$SOURCE/$1" ]; then
        cp "$SOURCE/$1" "$WORK/$1"
    else
        echo "Downloading $2" >&2
        curl -fsSL --proto '=https' -o "$WORK/$1" "$2"
    fi
    actual="$(sha256sum "$WORK/$1" | cut -d' ' -f1)"
    if [ "$actual" != "$3" ]; then
        echo "$1 does not match its pinned SHA-256 (expected $3, got $actual)" >&2
        exit 1
    fi
    echo "$WORK/$1"
}
mkdir "$WORK/staged"
cp "$(checked "$DET" "$MODEL_BASE/det/$DET" "$DET_SHA256")" "$WORK/staged/$DET"
cp "$(checked "$REC" "$MODEL_BASE/rec/$REC" "$REC_SHA256")" "$WORK/staged/$REC"
if [ -n "$ORT_LIBRARY" ]; then
    cp "$ORT_LIBRARY" "$WORK/staged/libonnxruntime.so"
else
    archive="$(checked "$ORT_NAME.tgz" "$ORT_URL" "$ORT_SHA256")"
    tar -xzf "$archive" -C "$WORK" "$ORT_NAME/lib/libonnxruntime.so.1.24.4" "$ORT_NAME/LICENSE" "$ORT_NAME/ThirdPartyNotices.txt"
    cp "$WORK/$ORT_NAME/lib/libonnxruntime.so.1.24.4" "$WORK/staged/libonnxruntime.so"
    cp "$WORK/$ORT_NAME/LICENSE" "$WORK/staged/LICENSE-onnxruntime.txt"
    cp "$WORK/$ORT_NAME/ThirdPartyNotices.txt" "$WORK/staged/ThirdPartyNotices-onnxruntime.txt"
fi
cat > "$WORK/staged/README.txt" <<'EOF'
Spectrum OCR engine (optional). Installed by scripts/install-ocr-engine.sh.
libonnxruntime.so: ONNX Runtime, MIT License, Copyright (c) Microsoft Corporation.
  See LICENSE-onnxruntime.txt and ThirdPartyNotices-onnxruntime.txt when present.
ch_PP-OCRv5_det_mobile.onnx, korean_PP-OCRv5_rec_mobile.onnx: PaddleOCR PP-OCRv5
  models (PaddlePaddle Authors), Apache License 2.0, converted to ONNX by RapidOCR.
  https://www.apache.org/licenses/LICENSE-2.0
EOF
mkdir -p "$DEST"
cp "$WORK"/staged/* "$DEST"/
echo "Installed. Spectrum processes started from now on use it; set SPECTRUM_OCR_ENGINE=off to turn it off."

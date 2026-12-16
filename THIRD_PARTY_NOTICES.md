# Third-party notices

This file covers the optional OCR engine (`crates/spectrum-observe/src/ppocr`, see [docs/contracts.md](docs/contracts.md#ocr-engine)). Licences of the Rust crates compiled into Spectrum are in each crate's Cargo metadata (`cargo metadata` lists them).

The repository and Spectrum's binaries contain no ONNX Runtime binary and no model file. `scripts/install-ocr-engine.ps1` and `scripts/install-ocr-engine.sh` download them, at the user's request, from the publishers below, check them against pinned hashes, and put them with their licence files in a per-user directory. No proprietary runtime is downloaded or distributed: `DirectML.dll` is the copy Windows ships, and CUDA and cuDNN are used only from the user's own installation.

## Fetched by the install scripts

| Component | Version | Licence | Source |
| --- | --- | --- | --- |
| ONNX Runtime, DirectML-enabled Windows x64 build (`onnxruntime.dll`) | 1.24.4 | MIT | NuGet package `Microsoft.ML.OnnxRuntime.DirectML` 1.24.4, published by Microsoft: `https://api.nuget.org/v3-flatcontainer/microsoft.ml.onnxruntime.directml/1.24.4/microsoft.ml.onnxruntime.directml.1.24.4.nupkg` (SHA-512 `ZjOyv495…mBTV4A==`, from the nuget.org catalog) |
| ONNX Runtime, Linux x64 / aarch64 CPU build (`libonnxruntime.so`) | 1.24.4 | MIT | GitHub release `microsoft/onnxruntime` v1.24.4: `onnxruntime-linux-x64-1.24.4.tgz` (SHA-256 `3a211fbe…cdb54b747`), `onnxruntime-linux-aarch64-1.24.4.tgz` (SHA-256 `866109a9…be9d4d7e`), as GitHub reports them |
| PaddleOCR PP-OCRv5 mobile text detector (`ch_PP-OCRv5_det_mobile.onnx`) | PP-OCRv5, ONNX conversion from RapidOCR 3.10.0 | Apache-2.0 | `https://www.modelscope.cn/models/RapidAI/RapidOCR/resolve/v3.10.0/onnx/PP-OCRv5/det/ch_PP-OCRv5_det_mobile.onnx` (SHA-256 `4d97c44a20d30a81aad087d6a396b08f786c4635742afc391f6621f5c6ae78ae`) |
| PaddleOCR PP-OCRv5 mobile Korean recognizer (`korean_PP-OCRv5_rec_mobile.onnx`) | as above | Apache-2.0 | `https://www.modelscope.cn/models/RapidAI/RapidOCR/resolve/v3.10.0/onnx/PP-OCRv5/rec/korean_PP-OCRv5_rec_mobile.onnx` (SHA-256 `cd6e2ea50f6943ca7271eb8c56a877a5a90720b7047fe9c41a2e541a25773c9b`) |

The full hashes are in the scripts. The model URLs and hashes are the ones RapidOCR 3.10.0 pins in `python/rapidocr/default_models.yaml`.

### ONNX Runtime

MIT License

Copyright (c) Microsoft Corporation

Permission is hereby granted, free of charge, to any person obtaining a copy of this software and associated documentation files (the "Software"), to deal in the Software without restriction, including without limitation the rights to use, copy, modify, merge, publish, distribute, sublicense, and/or sell copies of the Software, and to permit persons to whom the Software is furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.

The ONNX Runtime packages also carry `ThirdPartyNotices.txt` for the components built into them; the install scripts keep it as `ThirdPartyNotices-onnxruntime.txt`.

### PaddleOCR PP-OCRv5 models

Copyright (c) PaddlePaddle Authors. Licensed under the Apache License, Version 2.0 (<https://www.apache.org/licenses/LICENSE-2.0>). Converted to ONNX and published by RapidOCR (RapidAI, Apache-2.0). Distributed on an "AS IS" basis, without warranties or conditions of any kind.

## Compiled into Spectrum for the engine

| Crate | Licence |
| --- | --- |
| `ort`, `ort-sys` 2.0.0-rc.15 (pyke), without its binary download | MIT OR Apache-2.0 |
| `libloading` 0.9 | ISC |
| `sha2` 0.10 (RustCrypto) | MIT OR Apache-2.0 |

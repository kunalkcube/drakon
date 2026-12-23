# Third-party notices

Drakon is MIT-licensed (see [LICENSE](LICENSE)). It includes code and data from the projects below, whose licenses
require their notices to be kept with it.

Rust crates that Drakon depends on are licensed by their authors; `cargo deny check licenses` lists the licenses
allowed in the dependency tree (see [deny.toml](deny.toml)).

## FreeHand

Drakon began as a Rust port of [FreeHand](https://github.com/microsoft/FreeHand) by Microsoft, as it was in
December 2026. Much of Drakon is translated from FreeHand's Python source, including the agent loop, the system
prompt (`assets/prompt.md`), and the tool and setting descriptions.

Drakon is an independent project. It is not affiliated with or endorsed by Microsoft.

- **License:** MIT. Microsoft's copyright notice and the MIT permission notice are in [LICENSE](LICENSE).

## models.dev

The model limits and capabilities in `assets/model-metadata.json` were generated from the
[models.dev](https://github.com/anomalyco/models.dev) catalog.

```text
MIT License

Copyright (c) 2025 models.dev

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
```

## pi-mono

Parts of `crates/drakon-runtime/src/compaction.rs` are adapted from
[pi-mono](https://github.com/badlogic/pi-mono), by way of FreeHand's Python port of it.

```text
MIT License

Copyright (c) 2026 Earendil Inc.

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
```

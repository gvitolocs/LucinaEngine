# LucinaEngine

LucinaEngine is the web engine of [Lucinet](https://github.com/gvitolocs/Lucinet): layout, styling, the DOM, networking, media and painting. It is a fork of [Servo](https://github.com/servo/servo), the web engine written in Rust, and keeps Servo's history and licence. Most of the code here is the work of the Servo project and its contributors.

## How the parts fit together

| Part | What it does | Where |
| --- | --- | --- |
| Lucinet | the browser: windows, tabs, settings, passwords | [gvitolocs/Lucinet](https://github.com/gvitolocs/Lucinet) |
| LucinaEngine | the page engine | this repository |
| LucinaJS | JavaScript, in place of SpiderMonkey; a fork of Brimstone | [gvitolocs/LucinaJS](https://github.com/gvitolocs/LucinaJS) |
| luciwasmi | WebAssembly; a fork of wasmi | [gvitolocs/luciwasmi](https://github.com/gvitolocs/luciwasmi) |

Each part is pinned by commit in the one that uses it.

## What is different from Servo

- JavaScript runs in LucinaJS, behind Servo's `mozjs` interface (the cargo feature `brimstone`).
- The packages are named `lucina-*`.
- Changes across networking, TLS, storage, media, fonts, layout and scripting. They are one commit on top of the Servo commit this branch is based on, so `git diff` against that commit shows all of them.
- `third_party/` holds four more forks that the engine needs: WebRender, its glyph rasterizer, swgl, and a font library in Rust. Their own licence files are kept beside them.

## Branches

- `lucina`: this engine.
- `main`: Servo's main line, for taking its updates.

## State

Lucinet builds and runs with this code. Building the engine on its own is not supported yet: the layer that connects it to LucinaJS is not in a public repository so far.

## Licence

Mozilla Public License 2.0, as Servo (see [LICENSE](LICENSE)). The parts in `third_party/` keep their own licences; see [NOTICE](NOTICE).

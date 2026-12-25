# awsm-renderer

A WebGPU renderer in Rust for the browser, its scene editor, the MCP server that drives the editor, and the
loader that games use for exported scenes. [README.md](README.md) is the overview, `docs/` has the
details.

## Skills

They live in `.agents/skills/`. **When a request matches one, read its `SKILL.md` first and follow it**, also
when nobody names it:

| Somebody says something like | Read |
| --- | --- |
| "do a full release", "ship it", "publish the crates", "are the binaries built?", "release the kit" | [awsm-renderer-release](.agents/skills/awsm-renderer-release/SKILL.md) |
| "run the browser tests", "check it on a real GPU", "does it still look right?" | [awsm-renderer-browser-tests](.agents/skills/awsm-renderer-browser-tests/SKILL.md) |

## Working here

| | |
| --- | --- |
| Commands | `task --list` |
| What CI runs | `task lint` and `cargo test --all-features` |
| The renderer | `packages/crates/renderer`. How a frame is made: `docs/PERFORMANCE.md`, and `docs/FORWARD.md` for the other path |
| Shaders | askama templates in WGSL, next to their pass. `docs/SHADER_GUIDELINES.md` |
| What authors of custom materials rely on | `docs/dynamic-materials/contract-*.md`. Change the page and the code together |
| Running example scenes | `task test-scenes` and `task bundle-player`; add `?opaque=forward` for the forward path |

- CI has no GPU. A change to what is drawn needs a look in a browser.
- Never drop a GPU buffer or texture that is replaced: `gpu.replace_buffer` or `gpu.retire_buffer` destroys the old
  one. The garbage collector doesn't.
- A change an app can notice goes into `docs/RELEASE-NOTES-<version>.md`.
- Publishing, deploying and tagging only when the maintainer asks for a release.
- Commit messages, issues and docs are for people: short and plain, no local paths, nothing about prompts.

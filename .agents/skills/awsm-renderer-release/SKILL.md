---
name: awsm-renderer-release
description: >-
  Do a full release of awsm-renderer: the crates on crates.io, the scene editor
  and model tester on Cloudflare, the MCP and tool binaries on GitHub Releases,
  and the matching awsm-renderer-kit. Use when somebody says "do a full
  release", "release it", "ship 0.50.0", "publish the crates", "cut a version",
  "finish the release", "are the MCP binaries built?" or "release the kit".
---

# A full release

Run this on the maintainer's computer. It needs their crates.io login, the
Cloudflare token in `.env` and push rights. A cloud session has none of those: there,
get everything ready up to step 1 and say so.

Asking for a full release is the go-ahead for all of it, in this order. Stop
and ask only when a check fails in a way this page doesn't cover.
[docs/RELEASING.md](../../../docs/RELEASING.md) explains the parts.

Published crates and moved tags can't be taken back. So check first, and never
publish to get around a failure.

## 1. Ready?

```sh
git checkout main && git pull --ff-only
git status --short                                          # must be empty
awk '/^\[workspace\.package\]/{f=1} f&&/^version = /{print $3;exit}' Cargo.toml
git ls-remote --tags origin "v<version>"                    # must be empty, or this is a resumed release
gh run list --branch main --workflow test.yml --limit 1     # must be green, for this commit
gh auth status && npx wrangler --version
test -s .env && echo ".env is there"                        # never print what is in it
```

- **Version:** the one in `Cargo.toml`, unless they named another. If it is already
  on crates.io, bump it: patch for fixes, minor when existing code can stop
  compiling or looks different.
- **Release notes:** `docs/RELEASE-NOTES-<major.minor>.md` has a section for this version.
  Missing? Write it from the commits since the last tag, for people who use the
  renderer, and commit it.
- **The crates package:** `task crates-publish-dry-run`. With a new version it stops at
  the first crate that depends on another new one, because that one isn't on
  crates.io yet. That is expected; any other error is not.

Say in one line what you are about to release, then go on.

## 2. Publish

```sh
task publish -- <version>
```

It bumps if needed, tags, publishes the 17 crates in order, deploys both
frontends and pushes the tag. It takes a while: run it in the background and
follow its output.

**It can be run again.** It skips what is done: crates that are on crates.io, a
tag that exists. If crates.io says "too many requests", wait as long as it says and
run the same command again.

## 3. The binaries

The tag started the **Release** workflow. It isn't finished until the GitHub release
exists.

```sh
gh run list --workflow release.yml --limit 1
gh run watch <run-id> --exit-status
```

**macOS builds hang or fail for reasons that are GitHub's.** It happens often. A job normally takes under 15 minutes. When a macOS job sits in the
queue or runs long after Linux and Windows are done:

```sh
gh run cancel <run-id>                 # only if it hangs; wait until it has stopped
gh run rerun <run-id> --failed         # keeps the platforms that are done
```

Do that up to four times. Read the log first (`gh run view <run-id> --log-failed`): a
compile error is ours, and no rerun fixes it. Never re-tag for a runner problem.
`task tag-publish` is only for code that has to change after the tag, and only if
they agree, because people may have installed those binaries.

Then check that everything is attached:

```sh
gh release view v<version> --json assets --jq '.assets[].name'
```

There must be `awsm-renderer-scene-mcp`, `awsm-renderer-lod-bake-cli` and
`awsm-renderer-env-bake-cli`, each for `aarch64-apple-darwin`,
`x86_64-apple-darwin`, `x86_64-unknown-linux-gnu` and `x86_64-pc-windows-msvc`, their
installers, and `awsm-renderer-scene-editor.tar.xz`.

## 4. The kit

[awsm-renderer-kit](https://github.com/awsm-fun/awsm-renderer-kit) names the renderer version it is built for, so each renderer
release gets a kit release. It isn't on crates.io: apps use its git tag. Do this
after the crates are on crates.io.

Use the checkout next to this one (`../awsm-renderer-kit`), or clone it there. On an up-to-date, clean
`main`:

1. New kit version: the next patch, unless the kit's own API changes. Set it in `Cargo.toml` (`[workspace.package]`)
   and `js/kit-web.js` (`KIT_VERSION`).
2. The renderer version: the `awsm-renderer*` requirements in `Cargo.toml`, and "Built for awsm-renderer" in the
   README.
3. `cargo update`, for those crates.
4. An entry on top of `CHANGELOG.md`: "Built for awsm-renderer <version>.", and what an app will notice.
5. `scripts/check.sh` must pass. If the renderer changed an API the kit uses, fix the kit, and say what
   changed.
6. Commit as "<kit version>: awsm-renderer <version>", tag `v<kit version>`, push both.

## 5. Is it out?

```sh
for c in awsm-renderer awsm-renderer-scene-loader; do
  curl -s "https://index.crates.io/aw/sm/$c" | tail -1 | grep -o '"vers":"[^"]*"'
done
gh release view --json tagName --jq .tagName                # the new tag
curl -sI https://scene.awsm.fun | head -1
gh api repos/awsm-fun/awsm-renderer-kit/tags --jq '.[0].name'
```

Then tell them, briefly: the version, whether crates, editor, binaries and kit are out, each with a
link, how many reruns the binaries needed, and what is left to do in the projects that use it (raise
`awsm-renderer*` and the kit's tag together, then run the kit's `scripts/sync-js.sh`).
If something isn't out, say that first.

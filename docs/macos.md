# LayerCake on macOS

LayerCake is a fork of [LayerShop](https://github.com/SlavomirDurej/layershop), which is itself a
fork of [PhotoCraft](https://github.com/storytold/photocraft). The editor (PhotoCraft's code with
LayerShop's AI Gen panel) is built into the app. The local AI engine is not: the setup wizard
downloads it the first time you set up local AI, as it does on Windows.

## The app

`packaging/macos/package.sh --arch aarch64` builds `LayerCake.app` on a DMG
(`dist/release/layercake-<version>-macos-aarch64.dmg`). Without `MACOS_SIGN_IDENTITY` it is signed
ad hoc, so macOS refuses it on first open. Since macOS 15, right-click › Open no longer gets past
that: try to open LayerCake once, then go to System Settings › Privacy & Security and choose
**Open Anyway** (or run `xattr -dr com.apple.quarantine /Applications/LayerCake.app`). The `macOS`
workflow builds the DMG on every pull request and push to `main` and keeps it as a build artifact.

## Local AI on a Mac

The wizard's first screen asks, as on Windows, whether to use a ComfyUI you already run or to
install a new one.

- **Use my ComfyUI** works on any Mac: point LayerCake at your server and its models.
- **Install a new ComfyUI** needs a Mac with Apple silicon. ComfyUI publishes no ready-made build
  for the Mac, so the wizard puts the engine together in its own folder:
  1. a relocatable Python for Apple silicon from
     [python-build-standalone](https://github.com/astral-sh/python-build-standalone)'s releases,
  2. ComfyUI's source release for the pinned version from
     [Comfy-Org/ComfyUI](https://github.com/Comfy-Org/ComfyUI),
  3. ComfyUI's Python packages (PyTorch with Metal support and the rest of its
     `requirements.txt`), installed by that Python's pip from PyPI only (`--isolated`, so no pip
     setting of yours can send it elsewhere).

  Both archives are pinned in `crates/aisetup/manifest.json` by size and sha256, and the manifest
  refuses any other host or repository for them. Downloads resume, a damaged archive is fetched
  again, and stopping keeps what arrived: Continue picks up from there.

The models are the same files as on Windows. They have only been tested on NVIDIA cards; on a
Mac they run on the GPU through Metal, more slowly, and the larger ones need 32 GB of memory or
more. Cloud models work on any Mac.

A Mac's graphics share its memory, and macOS keeps about a quarter of it for itself and the other
apps, so the wizard counts three quarters of it as room for models: a 16 GB Mac starts on the
light preset, like a 12 GB card. Every ComfyUI that LayerCake starts on a Mac runs with
`PYTORCH_ENABLE_MPS_FALLBACK=1`, so an operation PyTorch has no Metal version of runs on the
processor instead of failing the job.

## Pinning a new engine

`python3 -I scripts/pin-macos-engine.py --measure` (on a Mac) downloads both archives for the
ComfyUI version in the manifest, checks the Python against its release's `SHA256SUMS`, installs
the engine once to measure its size, and writes the `macos_arm64` build into the manifest. The
`macOS` workflow runs it on a pull request whose manifest has no macOS build yet, or one for
another ComfyUI version than `comfy.version` (as after an upstream merge that moves ComfyUI on),
and commits the result to the branch.

## Staying up to date

The `Upstream sync` workflow merges LayerShop's `main` (and with it the PhotoCraft releases
LayerShop has taken in) into a branch once a week and opens a pull request. Nothing reaches
`main` until that pull request is merged. For the workflow to open pull requests, allow it under
Settings › Actions › General › Workflow permissions ("Allow GitHub Actions to create and approve
pull requests").

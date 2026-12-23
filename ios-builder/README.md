# NX2Apple iOS On-Device Builder (`ios-builder`)

`ios-builder` embeds the pure-Rust game conversion pipeline (`nxb-extract`, `nxb-rewrite`,
`nxb-split`, `nxb-xlate`, `nxb-shader`, `nxb-romfs`, `nxb-pack` from `v0lumehi/nxkit`) directly
inside the iOS/iPadOS 26+ shell app (`DmShell.app`), allowing Switch and Switch 2 dumps to be
converted on an iPhone or iPad without a Mac or Windows PC.

## How it works on iOS / iPadOS 26+

1. **In-process extraction, rewriting, and shader translation (`libnxbuilder_ios.a`):**
   - Decrypts Switch 1 NSP/XCI/NSZ with your `prod.keys` or unpacks Switch 2 `.nup` containers
     without keys into `Documents/games/<title_id>/romfs.img`.
   - Rewrites ARM64 NSO/NRO modules (`*.patched.bin`, `*.fixups.tsv`, `*.gates.tsv`).
   - Splits and translates Maxwell/Ampere shaders into Metal Shading Language (`.metal`) and
     packs `b-<chain>.img` (`DMROMFS1`).
2. **On-device Apple Metal compilation (patch `0124`):**
   - Because iOS has no standalone offline `metal` CLI compiler, `nvn_mtl.m`, `hle_vk.m`, and
     `hle_gl.m` compile `.metal` sources from `b-<chain>.img` directly via Apple's built-in
     `MTLDevice.newLibraryWithSource:options:error:` with `preserveInvariance = YES`.
3. **Hybrid execution (patch `0125` + `ShellBuilder`):**
   - **Direct Run (JIT active via StikDebug / TrollStore):** writes a `loader: "JIT"` bundle into
     `Documents/BuiltGames/<title_id>/` and launches immediately through `DmHostGeneric.framework`
     (`DM_JIT_LOAD=1`).
   - **No-JIT (stock iOS 26 + SideStore / LiveContainer / AltStore):** synthesizes a minimal
     Apple ITMS-90999 compliant ARM64 Mach-O `DmGame<title_id>.framework` (`loader: "FR"`, no
     `clang`/`lld`/SDK needed on-device), packs `Documents/export/NX2Apple.ipa` with the
     `com.apple.developer.kernel.increased-memory-limit` ad-hoc signature, and hands it off to
     SideStore, LiveContainer, or the iOS Share Sheet for on-device re-signing.

## Building `NX2Apple-iOS-Builder.ipa`

GitHub Actions builds the iOS IPA automatically via `.github/workflows/build-ios-app.yml`.
On a Mac with Xcode 26/27, Rust, and `xcodegen`:

```sh
python3 tools/engine.py sync
./ios-builder/build_xcframework.sh ios-builder/build/NXBuilderIOS.xcframework
python3 tools/build_ios_builder_ipa.py \
  --engine engine \
  --xcframework ios-builder/build/NXBuilderIOS.xcframework \
  --out dist/NX2Apple-iOS-Builder.ipa
```

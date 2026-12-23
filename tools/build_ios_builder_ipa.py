#!/usr/bin/env python3
"""Build the standalone NX2Apple iOS On-Device Builder IPA (`NX2Apple-iOS-Builder.ipa`).

Produces an unsigned, ad-hoc-entitled IPA containing:
  1. `DmShell.app` (SwiftUI library + `ShellBuilder` on-device converter UI)
  2. `Frameworks/DmHostGeneric.framework` (generic runtime-profile `dm/host` for both
     JIT direct-run games and on-device synthesized `FR` Mach-O game frameworks)
  3. Linked `NXBuilderIOS.xcframework` (Rust extraction, ARM64 NSO rewriter, Maxwell/Ampere
     shader splitter & MSL translator, Mach-O framework synthesizer)
  4. Bundled `profiles/` (`dm/games/<title_id>/*.tsv`) and shared fonts (`dm/font/`).

Sideload the resulting IPA with SideStore, AltStore Classic 2.2+, LiveContainer, or Xcode.
"""
from __future__ import annotations

import argparse
import os
import plistlib
import shutil
import subprocess
import sys
import tempfile
import zipfile
from pathlib import Path

REPO = Path(__file__).resolve().parents[1]

ENTITLEMENTS = {
    'com.apple.developer.kernel.increased-memory-limit': True,
}

PROFILE_EXTS = {'.tsv', '.json'}


def _run(cmd: list[str], *, cwd: Path | None = None, env: dict[str, str] | None = None) -> None:
    print(f'+ {" ".join(cmd)}', flush=True)
    r = subprocess.run(cmd, cwd=cwd, env=env)
    if r.returncode != 0:
        raise SystemExit(f'Command failed ({r.returncode}): {" ".join(cmd)}')


def _chain_version(engine: Path) -> str:
    hdr = (engine / 'dm' / 'gfx' / 'nvn' / 'dmsh_chain.h').read_text(encoding='utf-8')
    for line in hdr.splitlines():
        if line.startswith('#define DMSH_CHAIN "'):
            return line.split('"')[1]
    raise SystemExit('no DMSH_CHAIN in dm/gfx/nvn/dmsh_chain.h')


def _stage_profiles(engine: Path, out_profiles: Path) -> int:
    """Copy compact game profile metadata (`*.tsv`, `*.json`) into `out_profiles`."""
    games_dir = engine / 'dm' / 'games'
    out_profiles.mkdir(parents=True, exist_ok=True)
    count = 0
    if not games_dir.is_dir():
        return 0
    for child in sorted(games_dir.iterdir()):
        if not child.is_dir() or not (child / 'game.tsv').is_file():
            continue
        dst = out_profiles / child.name
        dst.mkdir(parents=True, exist_ok=True)
        for f in child.iterdir():
            if f.is_file() and f.suffix.lower() in PROFILE_EXTS:
                shutil.copy2(f, dst / f.name)
        count += 1
    return count


def _prepare_fonts(engine: Path, font_dir: Path) -> None:
    font_dir.mkdir(parents=True, exist_ok=True)
    std_dst = font_dir / 'standard.ttf'
    if not std_dst.is_file():
        for cand in (
            Path('/System/Library/Fonts/Supplemental/Arial Unicode.ttf'),
            Path('/System/Library/Fonts/Helvetica.ttc'),
        ):
            if cand.is_file():
                shutil.copy2(cand, std_dst)
                break
    ext_dst = font_dir / 'nintendo_ext.ttf'
    if not ext_dst.is_file():
        make_ext = engine / 'dm' / 'tools' / 'make_ext_font.py'
        letter = Path('/System/Library/Fonts/Supplemental/Arial Rounded Bold.ttf')
        if make_ext.is_file() and letter.is_file():
            subprocess.run([sys.executable, str(make_ext), str(ext_dst), str(letter)], check=False)


def _build_generic_host_framework(engine: Path, work: Path) -> Path:
    """Compile `DmHostGeneric.framework` (runtime-profile dm/host + ShellGlue.m, no embed.S)."""
    ios_src = engine / 'dm' / 'ios'
    proj_dir = work / 'generic-host'
    dd = work / 'dd-host'
    proj_dir.mkdir(parents=True, exist_ok=True)

    gen = proj_dir / 'Gen'
    (gen / 'profile').mkdir(parents=True, exist_ok=True)

    # Generate a default runtime-profile header (runtime-profile patch 0001 reads DM_PROFILE at runtime)
    games_dir = engine / 'dm' / 'games'
    seed_game = next(
        (d for d in sorted(games_dir.iterdir()) if d.is_dir() and (d / 'game.tsv').is_file()),
        None,
    )
    if seed_game is None:
        raise SystemExit(f'No game profiles found under {games_dir}')
    _run([sys.executable, str(engine / 'dm' / 'games' / 'game.py'), 'header', str(seed_game),
          str(gen / 'profile' / 'game_profile.h')])

    # Compile shared host MSL kernels into host_msl_gen.h
    msl_srcs = sorted((engine / 'dm' / 'gfx' / 'msl').glob('*.metal'))
    if msl_srcs:
        _run([
            sys.executable, str(engine / 'dm' / 'gfx' / 'tools' / 'host_msl.py'),
            '--sdk', 'iphoneos', '--min', '18.0',
            str(gen / 'profile' / 'host_msl_gen.h'),
            *[str(s) for s in msl_srcs],
        ])

    # Collect host C/ObjC/ASM sources matching dm/host/Makefile (excluding *_mac.*)
    host_dir = engine / 'dm' / 'host'
    gfx_dir = engine / 'dm' / 'gfx'
    vpx_dir = engine / 'dm' / 'third_party' / 'libvpx'
    dav1d_dir = engine / 'dm' / 'third_party' / 'dav1d'

    sources = [
        str(ios_src / 'framework' / 'ShellGlue.m'),
        str(ios_src / 'Sources' / 'front_ios.m'),
        str(ios_src / 'Sources' / 'DmGamepad.m'),
        str(ios_src / 'Sources' / 'CloudSaves.m'),
        str(ios_src / 'Sources' / 'SaveSync.m'),
        str(ios_src / 'Sources' / 'DataBookmark.m'),
        str(ios_src / 'Sources' / 'GameMenu.swift'),
        str(ios_src / 'Sources' / 'LauncherSettings.swift'),
    ]
    for name in (
        'main.c', 'loader.c', 'hle.c', 'crash.c', 'probe.c', 'thread.c',
        'save_sync.c', 'memstat.m', 'haptics_apple.m', 'pad_switch2_apple.m',
        'web_apple.m', 'entry.S',
    ):
        p = host_dir / name
        if p.is_file():
            sources.append(str(p))
    for p in sorted(host_dir.glob('hle_*.c')):
        sources.append(str(p))
    for sub in ('', 'nvn', 'tex', 'vk', 'gl'):
        d = gfx_dir / sub if sub else gfx_dir
        if not d.is_dir():
            continue
        for ext in ('*.c', '*.m', '*.S'):
            for p in sorted(d.glob(ext)):
                sources.append(str(p))
    if vpx_dir.is_dir():
        for p in sorted(vpx_dir.rglob('*.c')):
            sources.append(str(p))
    if dav1d_dir.is_dir():
        for p in sorted((dav1d_dir / 'src').glob('*.c')):
            if not p.name.endswith('_tmpl.c'):
                sources.append(str(p))
        arm_cpu = dav1d_dir / 'src' / 'arm' / 'cpu.c'
        if arm_cpu.is_file():
            sources.append(str(arm_cpu))
        for p in sorted((dav1d_dir / 'config' / 'tmpl').glob('*.c')):
            sources.append(str(p))
        for p in sorted((dav1d_dir / 'src' / 'arm' / '64').glob('*.S')):
            if not p.name.endswith('_tmpl.S') and p.name != 'util.S':
                sources.append(str(p))

    incs = [
        str(gen / 'profile'),
        str(host_dir),
        str(gfx_dir / 'nvn' / 'include'),
        str(engine / 'dm' / 'third_party' / 'vulkan-headers' / 'include'),
        str(engine / 'dm' / 'third_party' / 'stb_vorbis'),
        str(vpx_dir),
        str(vpx_dir / 'config'),
        str(ios_src / 'Sources'),
        str(ios_src / 'Shell'),
        str(ios_src / 'framework'),
    ]
    if dav1d_dir.is_dir():
        incs += [str(dav1d_dir / 'include'), str(dav1d_dir), str(dav1d_dir / 'config')]

    # Build project.yml for DmHostGeneric.framework
    src_yaml = []
    for s in sources:
        if Path(s).name == 'main.c':
            src_yaml.append(f'      - path: "{s}"\n        compilerFlags: ["-Dmain=dm_main"]')
        else:
            src_yaml.append(f'      - path: "{s}"')

    inc_flags = ' '.join(f'-I"{i}"' for i in incs)
    yml = f"""name: DmHostGeneric
options:
  bundleIdPrefix: org.nxnative
  deploymentTarget:
    iOS: '26.0'
targets:
  DmHostGeneric:
    type: framework
    platform: iOS
    sources:
{chr(10).join(src_yaml)}
    settings:
      base:
        PRODUCT_BUNDLE_IDENTIFIER: org.nxnative.host.generic
        PRODUCT_NAME: DmHostGeneric
        DEFINES_MODULE: NO
        SWIFT_VERSION: '6.0'
        CODE_SIGNING_ALLOWED: NO
        CODE_SIGNING_REQUIRED: NO
        OTHER_CFLAGS: "$(inherited) -DDM_SHELL_FRAMEWORK=1 -DDM_RUNTIME_PROFILE=1 {inc_flags}"
        OTHER_LDFLAGS: "$(inherited) -Wl,-adhoc_codesign -lz -lbz2 -lc++"
    dependencies:
      - sdk: QuartzCore.framework
      - sdk: Metal.framework
      - sdk: MetalFX.framework
      - sdk: GameController.framework
      - sdk: CoreHaptics.framework
      - sdk: AudioToolbox.framework
      - sdk: AVFAudio.framework
      - sdk: VideoToolbox.framework
      - sdk: CoreMedia.framework
      - sdk: CoreVideo.framework
      - sdk: ImageIO.framework
      - sdk: UniformTypeIdentifiers.framework
      - sdk: CoreMotion.framework
      - sdk: CoreText.framework
      - sdk: UIKit.framework
      - sdk: Foundation.framework
      - sdk: Security.framework
      - sdk: UserNotifications.framework
"""
    (proj_dir / 'project.yml').write_text(yml, encoding='utf-8')
    _run(['xcodegen', 'generate', '-q'], cwd=proj_dir)
    _run([
        'xcodebuild',
        '-project', str(proj_dir / 'DmHostGeneric.xcodeproj'),
        '-scheme', 'DmHostGeneric',
        '-configuration', 'Release',
        '-destination', 'generic/platform=iOS',
        '-derivedDataPath', str(dd),
        'CODE_SIGNING_ALLOWED=NO',
        'CODE_SIGNING_REQUIRED=NO',
        'CODE_SIGN_IDENTITY=',
        'build',
    ])
    built = dd / 'Build' / 'Products' / 'Release-iphoneos' / 'DmHostGeneric.framework'
    if not built.is_dir():
        raise SystemExit(f'Expected DmHostGeneric.framework at {built}')
    return built


def _pack_ipa(app_dir: Path, out_ipa: Path) -> None:
    out_ipa.parent.mkdir(parents=True, exist_ok=True)
    tmp = out_ipa.with_suffix('.ipa.tmp')
    if tmp.exists():
        tmp.unlink()
    with zipfile.ZipFile(tmp, 'w', compression=zipfile.ZIP_STORED, allowZip64=True) as zf:
        for p in sorted(app_dir.rglob('*')):
            if p.is_dir():
                continue
            rel = Path('Payload') / app_dir.name / p.relative_to(app_dir)
            zi = zipfile.ZipInfo(rel.as_posix())
            zi.compress_type = zipfile.ZIP_STORED
            is_exec = (
                p == app_dir / 'DmShell'
                or (p.parent.suffix == '.framework' and p.name == p.parent.stem)
            )
            mode = 0o100755 if is_exec else 0o100644
            zi.external_attr = mode << 16
            zf.writestr(zi, p.read_bytes())
    os.replace(tmp, out_ipa)


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument('--engine', type=Path, default=REPO / 'engine')
    ap.add_argument('--xcframework', type=Path, default=REPO / 'ios-builder' / 'build' / 'NXBuilderIOS.xcframework')
    ap.add_argument('--out', type=Path, default=REPO / 'dist' / 'NX2Apple-iOS-Builder.ipa')
    args = ap.parse_args()

    engine = args.engine.resolve()
    ios_src = engine / 'dm' / 'ios'
    pkg_dir = REPO / 'frontend-ios'
    if not (ios_src / 'project-shell.yml').is_file():
        raise SystemExit(f'Missing {ios_src / "project-shell.yml"} — run `python3 tools/engine.py sync` first.')

    chain = _chain_version(engine)
    fork_patches_file = engine / 'dm' / 'fork_patches.txt'
    fork_patches = ''
    if fork_patches_file.is_file():
        fork_patches = ','.join(
            ln.strip() for ln in fork_patches_file.read_text(encoding='utf-8').splitlines() if ln.strip()
        )

    with tempfile.TemporaryDirectory(prefix='nx2apple_ios_builder_') as td:
        work = Path(td)
        generic_fw = _build_generic_host_framework(engine, work)

        s = work / 'shell'
        dd = work / 'dd-shell'
        s.mkdir(parents=True)
        for item in ('Sources', 'Shell', 'tools'):
            os.symlink(ios_src / item, s / item)

        gen = s / 'Gen'
        _prepare_fonts(engine, gen / 'dm' / 'font')
        n_profiles = _stage_profiles(engine, gen / 'profiles')
        print(f'Staged {n_profiles} game profiles into Gen/profiles', flush=True)

        (gen / 'Assets.xcassets').mkdir(parents=True, exist_ok=True)
        (gen / 'Assets.xcassets' / 'Contents.json').write_text(
            '{"info":{"author":"xcode","version":1}}\n', encoding='utf-8'
        )
        (gen / 'dm.xcconfig').write_text('', encoding='utf-8')

        # Inject DmHostGeneric.framework and NXBuilderIOS.xcframework into project-shell.yml
        tpl_lines = (ios_src / 'project-shell.yml').read_text(encoding='utf-8').splitlines()
        out_lines = []
        for ln in tpl_lines:
            if ln.lstrip().startswith('# @FRAMEWORKS@'):
                out_lines.append(f'      - framework: "{generic_fw}"')
                out_lines.append('        embed: true')
                out_lines.append('        link: false')
                if args.xcframework.exists():
                    out_lines.append(f'      - framework: "{args.xcframework.resolve()}"')
                    out_lines.append('        embed: false')
                    out_lines.append('        link: true')
            else:
                out_lines.append(ln)
        (s / 'project.yml').write_text('\n'.join(out_lines) + '\n', encoding='utf-8')

        env = dict(
            os.environ,
            LC_ALL='C',
            DM_SHELL_PACKAGE=str(pkg_dir),
            DM_BUNDLE_ID='org.nxnative.shell',
            DM_TEAM_ID='0000000000',
            DM_SHELL_NAME='NX2Apple',
            DM_APP_VERSION='1.4.0',
            DM_FORK_PATCHES=fork_patches,
        )
        _run(['xcodegen', 'generate', '-q'], cwd=s, env=env)

        info_p = gen / 'Info.plist'
        info = plistlib.loads(info_p.read_bytes())
        info['DMChain'] = f'b-{chain}'
        info['DMForkPatches'] = fork_patches
        info['UIFileSharingEnabled'] = True
        info['LSSupportsOpeningDocumentsInPlace'] = True
        info_p.write_bytes(plistlib.dumps(info, fmt=plistlib.FMT_XML))

        # Force-load libnxbuilder_ios.a symbols so dlsym(RTLD_DEFAULT, "nxbuilder_*") always resolves
        extra_ldflags = '$(inherited) -Wl,-adhoc_codesign -Wl,-export_dynamic'
        _run([
            'xcodebuild',
            '-project', str(s / 'DmShell.xcodeproj'),
            '-scheme', 'DmShell',
            '-configuration', 'Release',
            '-destination', 'generic/platform=iOS',
            '-derivedDataPath', str(dd),
            'CODE_SIGNING_ALLOWED=NO',
            'CODE_SIGNING_REQUIRED=NO',
            'CODE_SIGN_IDENTITY=',
            f'OTHER_LDFLAGS={extra_ldflags}',
            'build',
        ], cwd=s, env=env)

        app_dir = dd / 'Build' / 'Products' / 'Release-iphoneos' / 'DmShell.app'
        if not (app_dir / 'DmShell').is_file():
            raise SystemExit(f'Expected DmShell.app at {app_dir}')

        # Copy profiles directory into bundle resources if not already copied
        if not (app_dir / 'profiles').is_dir() and (gen / 'profiles').is_dir():
            shutil.copytree(gen / 'profiles', app_dir / 'profiles')

        # Ad-hoc sign DmShell with Increased Memory Limit entitlement
        ent_plist = work / 'entitlements.plist'
        ent_plist.write_bytes(plistlib.dumps(ENTITLEMENTS, fmt=plistlib.FMT_XML))
        _run(['codesign', '--force', '--sign', '-', '--entitlements', str(ent_plist), str(app_dir / 'DmShell')])

        _pack_ipa(app_dir, args.out.resolve())
        sz_mb = args.out.resolve().stat().st_size / (1024 * 1024)
        print(f'Wrote {args.out.resolve()} ({sz_mb:.1f} MiB)', flush=True)
    return 0


if __name__ == '__main__':
    raise SystemExit(main())

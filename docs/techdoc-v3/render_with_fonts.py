#!/usr/bin/env python3
"""Run the canonical DOCX renderer with CJK fonts in its isolated HOME.

The bundled renderer deliberately gives LibreOffice a fresh, writable HOME.
On macOS that profile cannot see fonts installed only in ~/Library/Fonts,
which makes CJK glyphs disappear from an otherwise valid PDF.  This wrapper
keeps the canonical conversion pipeline and copies the four document fonts
into the per-run profile before LibreOffice starts.
"""

from __future__ import annotations

import importlib.util
import os
import shutil
import sys
from pathlib import Path


RENDERER = Path(
    "/Users/chen/.codex/plugins/cache/openai-primary-runtime/documents/"
    "26.801.11242/skills/documents/render_docx.py"
)
FONT_SOURCES = (
    Path("/Users/chen/Library/Fonts/NotoSansCJKsc-Regular.otf"),
    Path("/Users/chen/Library/Fonts/NotoSansCJKsc-Bold.otf"),
    Path("/Users/chen/Library/Fonts/NotoSerifCJKsc-Regular.otf"),
    Path("/Users/chen/Library/Fonts/NotoSerifCJKsc-Medium.otf"),
    Path("/Users/chen/Library/Fonts/NotoSerifCJKsc-SemiBold.otf"),
    Path("/Users/chen/Library/Fonts/NotoSerifCJKsc-Bold.otf"),
)


def _load_renderer():
    spec = importlib.util.spec_from_file_location("canonical_render_docx", RENDERER)
    if spec is None or spec.loader is None:
        raise RuntimeError(f"cannot load renderer: {RENDERER}")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def main() -> None:
    renderer = _load_renderer()
    original_build_env = renderer._build_lo_env

    def build_env_with_fonts(user_profile: str) -> dict:
        font_dir = Path(user_profile) / "Library" / "Fonts"
        font_dir.mkdir(parents=True, exist_ok=True)
        for source in FONT_SOURCES:
            if not source.is_file():
                raise FileNotFoundError(source)
            target = font_dir / source.name
            shutil.copy2(source, target)

        cache_dir = Path(user_profile) / "fontconfig-cache"
        cache_dir.mkdir(parents=True, exist_ok=True)
        fontconfig = Path(user_profile) / "fonts.conf"
        fontconfig.write_text(
            '<?xml version="1.0"?>\n'
            '<!DOCTYPE fontconfig SYSTEM "fonts.dtd">\n'
            "<fontconfig>\n"
            f"  <dir>{font_dir}</dir>\n"
            "  <dir>/System/Library/Fonts</dir>\n"
            "  <dir>/Library/Fonts</dir>\n"
            f"  <cachedir>{cache_dir}</cachedir>\n"
            "</fontconfig>\n",
            encoding="utf-8",
        )

        env = original_build_env(user_profile)
        env["SAL_FONTPATH"] = str(font_dir)
        env["FONTCONFIG_FILE"] = str(fontconfig)
        return env

    renderer._build_lo_env = build_env_with_fonts
    renderer.main()


if __name__ == "__main__":
    main()

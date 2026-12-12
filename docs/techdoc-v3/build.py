#!/usr/bin/env python3
"""Build the RyOS engineering-paper DOCX.

Pipeline:
  content.py -> DOCX -> documents/render_docx.py -> PDF/PNG QA

The layout is based on the documents skill's ``narrative_proposal`` preset,
with one named override set: A4 academic paper geometry and CJK typography.
"""

from __future__ import annotations

import hashlib
import os
import re
import subprocess
import sys
from copy import deepcopy
from pathlib import Path
from typing import Iterable

from PIL import Image, ImageDraw, ImageFont
from docx import Document
from docx.enum.section import WD_SECTION
from docx.enum.style import WD_STYLE_TYPE
from docx.enum.table import WD_CELL_VERTICAL_ALIGNMENT, WD_TABLE_ALIGNMENT
from docx.enum.text import WD_ALIGN_PARAGRAPH, WD_BREAK, WD_LINE_SPACING, WD_TAB_LEADER
from docx.oxml import OxmlElement
from docx.oxml.ns import qn
from docx.shared import Cm, Inches, Pt, RGBColor

from technical_content import (
    ABSTRACT,
    AUTHOR,
    DATE,
    SUBTITLE,
    TECHNICAL_CHAPTERS,
    TITLE,
)
from technical_figures import CAPTIONS as TECHNICAL_FIG_CAPTIONS
from technical_figures import make_technical_figures


ROOT = Path(__file__).resolve().parent
REPO = ROOT.parent.parent
OUT = REPO / "docs" / "build-v3"
FIG = ROOT / "figures"
OUT.mkdir(parents=True, exist_ok=True)
FIG.mkdir(parents=True, exist_ok=True)

# ---- Named token map -----------------------------------------------------
# Base preset: narrative_proposal.
# Override: academic_acm_adapted_v1, distilled from copy.pdf.
PAGE_W = Cm(21.0)
PAGE_H = Cm(29.7)
MARGIN_TOP = Cm(2.0)
MARGIN_BOTTOM = Cm(1.9)
MARGIN_LEFT = Cm(2.2)
MARGIN_RIGHT = Cm(2.0)
HEADER_DIST = Cm(0.82)
FOOTER_DIST = Cm(0.82)
CONTENT_W_CM = 16.8

# The custom renderer copies these families into LibreOffice's isolated HOME.
CJK_SERIF = "Noto Serif CJK SC Medium"
CJK_SERIF_MEDIUM = "Noto Serif CJK SC Medium"
CJK_SERIF_SEMIBOLD = "Noto Serif CJK SC SemiBold"
CJK_SERIF_BOLD = "Noto Serif CJK SC Bold"
CJK_SANS = "Noto Sans CJK SC Medium"
LATIN = "STIX Two Text"
MONO = "Menlo"

INK = "111111"
MUTED = "555555"
LIGHT = "F5F5F3"
MID = "D7D7D3"
DARK = "333333"
ACCENT = "355C7D"
SECONDARY = "C06C4E"
ACCENT_LIGHT = "EFF3F5"
WHITE = "FFFFFF"

BODY_SIZE = 10.2
BODY_AFTER = 0.7
BODY_LINE = 1.20
H1_SIZE = 15.5
H2_SIZE = 11.6
H3_SIZE = 10.2
CAPTION_SIZE = 8.3
NOTE_SIZE = 7.9

SANS_REG_PATH = "/Users/chen/Library/Fonts/NotoSansCJKsc-Regular.otf"
# Academic figures use Medium as the strongest sans weight.  The reference
# paper avoids the poster-like Bold/Black hierarchy common in generated cards.
SANS_BOLD_PATH = "/Users/chen/Library/Fonts/NotoSansCJKsc-Medium.otf"
SERIF_REG_PATH = "/Users/chen/Library/Fonts/NotoSerifCJKsc-Regular.otf"
SERIF_MEDIUM_PATH = "/Users/chen/Library/Fonts/NotoSerifCJKsc-Medium.otf"
SERIF_SEMIBOLD_PATH = "/Users/chen/Library/Fonts/NotoSerifCJKsc-SemiBold.otf"


def _rgb(hex_color: str) -> RGBColor:
    return RGBColor.from_string(hex_color)


def _set_run_font(run, *, cjk=CJK_SERIF, latin=LATIN, size=BODY_SIZE,
                  bold=False, italic=False, color=INK):
    # LibreOffice headless may ignore EastAsia fallback when ascii/hAnsi points
    # at a Latin-only font. Bind mixed prose to one CJK family; code remains mono.
    resolved = latin if latin == MONO else cjk
    run.font.name = resolved
    run._element.get_or_add_rPr().rFonts.set(qn("w:ascii"), resolved)
    run._element.get_or_add_rPr().rFonts.set(qn("w:hAnsi"), resolved)
    run._element.get_or_add_rPr().rFonts.set(qn("w:eastAsia"), resolved)
    run.font.size = Pt(size)
    run.font.bold = bold
    run.font.italic = italic
    run.font.color.rgb = _rgb(color)
    return run


def _set_cell_shading(cell, fill: str):
    tc_pr = cell._tc.get_or_add_tcPr()
    shd = tc_pr.find(qn("w:shd"))
    if shd is None:
        shd = OxmlElement("w:shd")
        tc_pr.append(shd)
    shd.set(qn("w:fill"), fill)
    shd.set(qn("w:val"), "clear")


def _set_cell_margins(cell, top=70, start=100, bottom=70, end=100):
    tc = cell._tc
    tc_pr = tc.get_or_add_tcPr()
    tc_mar = tc_pr.first_child_found_in("w:tcMar")
    if tc_mar is None:
        tc_mar = OxmlElement("w:tcMar")
        tc_pr.append(tc_mar)
    for m, v in (("top", top), ("start", start), ("bottom", bottom), ("end", end)):
        node = tc_mar.find(qn(f"w:{m}"))
        if node is None:
            node = OxmlElement(f"w:{m}")
            tc_mar.append(node)
        node.set(qn("w:w"), str(v))
        node.set(qn("w:type"), "dxa")


def _set_cell_border(cell, **edges):
    tc_pr = cell._tc.get_or_add_tcPr()
    tc_borders = tc_pr.first_child_found_in("w:tcBorders")
    if tc_borders is None:
        tc_borders = OxmlElement("w:tcBorders")
        tc_pr.append(tc_borders)
    for edge in ("top", "left", "bottom", "right", "insideH", "insideV", "start", "end"):
        edge_data = edges.get(edge)
        tag = qn(f"w:{edge}")
        element = tc_borders.find(tag)
        if edge_data is None:
            if element is not None:
                tc_borders.remove(element)
            continue
        if element is None:
            element = OxmlElement(f"w:{edge}")
            tc_borders.append(element)
        for key in ("val", "sz", "space", "color"):
            if key in edge_data:
                element.set(qn(f"w:{key}"), str(edge_data[key]))


def _set_table_widths(table, widths_cm: list[float]):
    table.autofit = False
    table.alignment = WD_TABLE_ALIGNMENT.CENTER
    tbl_pr = table._tbl.tblPr
    tbl_w = tbl_pr.find(qn("w:tblW"))
    if tbl_w is None:
        tbl_w = OxmlElement("w:tblW")
        tbl_pr.append(tbl_w)
    tbl_w.set(qn("w:w"), str(int(sum(widths_cm) / 2.54 * 1440)))
    tbl_w.set(qn("w:type"), "dxa")
    grid = table._tbl.tblGrid
    for child in list(grid):
        grid.remove(child)
    for width in widths_cm:
        col = OxmlElement("w:gridCol")
        col.set(qn("w:w"), str(int(width / 2.54 * 1440)))
        grid.append(col)
    for row in table.rows:
        for cell, width in zip(row.cells, widths_cm):
            cell.width = Cm(width)
            tc_pr = cell._tc.get_or_add_tcPr()
            tc_w = tc_pr.find(qn("w:tcW"))
            if tc_w is None:
                tc_w = OxmlElement("w:tcW")
                tc_pr.append(tc_w)
            tc_w.set(qn("w:w"), str(int(width / 2.54 * 1440)))
            tc_w.set(qn("w:type"), "dxa")


def _set_keep_with_next(paragraph, value=True):
    p_pr = paragraph._p.get_or_add_pPr()
    k = p_pr.find(qn("w:keepNext"))
    if value and k is None:
        p_pr.append(OxmlElement("w:keepNext"))
    elif not value and k is not None:
        p_pr.remove(k)


def _set_repeat_table_header(row):
    tr_pr = row._tr.get_or_add_trPr()
    tbl_header = OxmlElement("w:tblHeader")
    tbl_header.set(qn("w:val"), "true")
    tr_pr.append(tbl_header)


def _set_page_field(paragraph):
    field = OxmlElement("w:fldSimple")
    field.set(qn("w:instr"), "PAGE")
    run = OxmlElement("w:r")
    r_pr = OxmlElement("w:rPr")
    color = OxmlElement("w:color")
    color.set(qn("w:val"), MUTED)
    size = OxmlElement("w:sz")
    size.set(qn("w:val"), "16")
    r_pr.extend([color, size])
    text = OxmlElement("w:t")
    text.text = "1"
    run.extend([r_pr, text])
    field.append(run)
    paragraph._p.append(field)


def _clear_paragraph_content(paragraph):
    """Keep paragraph properties but remove prior runs/fields."""
    for child in list(paragraph._p):
        if child.tag != qn("w:pPr"):
            paragraph._p.remove(child)


def _set_update_fields(doc):
    settings = doc.settings._element
    update = settings.find(qn("w:updateFields"))
    if update is None:
        update = OxmlElement("w:updateFields")
        settings.append(update)
    update.set(qn("w:val"), "true")


def _add_toc_line(doc, title: str, page: int):
    p = doc.add_paragraph()
    p.paragraph_format.first_line_indent = Cm(0)
    p.paragraph_format.space_before = Pt(0)
    p.paragraph_format.space_after = Pt(1.0)
    p.paragraph_format.line_spacing = 1.0
    p.paragraph_format.tab_stops.add_tab_stop(Cm(16.3), leader=WD_TAB_LEADER.DOTS)
    _set_run_font(p.add_run(f"{title}\t{page}"), cjk=CJK_SERIF, size=8.2, color=INK)


def _style_doc(doc: Document):
    sec = doc.sections[0]
    sec.page_width = PAGE_W
    sec.page_height = PAGE_H
    sec.top_margin = MARGIN_TOP
    sec.bottom_margin = MARGIN_BOTTOM
    sec.left_margin = MARGIN_LEFT
    sec.right_margin = MARGIN_RIGHT
    sec.header_distance = HEADER_DIST
    sec.footer_distance = FOOTER_DIST

    normal = doc.styles["Normal"]
    normal.font.name = CJK_SERIF
    normal._element.rPr.rFonts.set(qn("w:ascii"), CJK_SERIF)
    normal._element.rPr.rFonts.set(qn("w:hAnsi"), CJK_SERIF)
    normal._element.rPr.rFonts.set(qn("w:eastAsia"), CJK_SERIF)
    normal.font.size = Pt(BODY_SIZE)
    normal.font.color.rgb = _rgb(INK)
    # LibreOffice expands CJK glyph spacing aggressively when a line contains
    # long Latin identifiers.  Left alignment keeps the source spacing intact
    # and avoids artificial gaps such as “虚 拟 内 存”.
    normal.paragraph_format.alignment = WD_ALIGN_PARAGRAPH.LEFT
    normal.paragraph_format.space_before = Pt(0)
    normal.paragraph_format.space_after = Pt(BODY_AFTER)
    normal.paragraph_format.line_spacing = BODY_LINE
    normal.paragraph_format.first_line_indent = Cm(0.74)
    normal.paragraph_format.widow_control = True

    for name, family, size, before, after, color in [
        ("Title", CJK_SERIF_SEMIBOLD, 24, 0, 8, INK),
        ("Heading 1", CJK_SERIF_MEDIUM, H1_SIZE, 0, 7, INK),
        ("Heading 2", CJK_SERIF_MEDIUM, H2_SIZE, 7, 2, INK),
        ("Heading 3", CJK_SERIF_MEDIUM, H3_SIZE, 4, 1, DARK),
    ]:
        st = doc.styles[name]
        st.font.name = family
        st._element.rPr.rFonts.set(qn("w:ascii"), family)
        st._element.rPr.rFonts.set(qn("w:hAnsi"), family)
        st._element.rPr.rFonts.set(qn("w:eastAsia"), family)
        st.font.size = Pt(size)
        st.font.bold = False
        st.font.color.rgb = _rgb(color)
        st.paragraph_format.space_before = Pt(before)
        st.paragraph_format.space_after = Pt(after)
        st.paragraph_format.keep_with_next = True
        st.paragraph_format.keep_together = True
        st.paragraph_format.first_line_indent = Cm(0)
        st.paragraph_format.line_spacing = 1.08

    # Academic-specific styles.
    styles = doc.styles
    if "Paper Subtitle" not in styles:
        st = styles.add_style("Paper Subtitle", WD_STYLE_TYPE.PARAGRAPH)
        st.font.name = CJK_SERIF
        st._element.rPr.rFonts.set(qn("w:ascii"), CJK_SERIF)
        st._element.rPr.rFonts.set(qn("w:hAnsi"), CJK_SERIF)
        st._element.rPr.rFonts.set(qn("w:eastAsia"), CJK_SERIF)
        st.font.size = Pt(11.5)
        st.font.color.rgb = _rgb(INK)
        st.paragraph_format.alignment = WD_ALIGN_PARAGRAPH.CENTER
        st.paragraph_format.space_after = Pt(8)
    if "Figure Caption" not in styles:
        st = styles.add_style("Figure Caption", WD_STYLE_TYPE.PARAGRAPH)
        st.font.name = CJK_SERIF
        st._element.rPr.rFonts.set(qn("w:ascii"), CJK_SERIF)
        st._element.rPr.rFonts.set(qn("w:hAnsi"), CJK_SERIF)
        st._element.rPr.rFonts.set(qn("w:eastAsia"), CJK_SERIF)
        st.font.size = Pt(CAPTION_SIZE)
        st.font.color.rgb = _rgb(DARK)
        st.paragraph_format.alignment = WD_ALIGN_PARAGRAPH.CENTER
        st.paragraph_format.space_before = Pt(2)
        st.paragraph_format.space_after = Pt(4)
        st.paragraph_format.keep_with_next = False
        st.paragraph_format.first_line_indent = Cm(0)
    if "Table Note" not in styles:
        st = styles.add_style("Table Note", WD_STYLE_TYPE.PARAGRAPH)
        st.font.name = CJK_SERIF
        st._element.rPr.rFonts.set(qn("w:ascii"), CJK_SERIF)
        st._element.rPr.rFonts.set(qn("w:hAnsi"), CJK_SERIF)
        st._element.rPr.rFonts.set(qn("w:eastAsia"), CJK_SERIF)
        st.font.size = Pt(NOTE_SIZE)
        st.font.color.rgb = _rgb(MUTED)
        st.paragraph_format.space_before = Pt(2)
        st.paragraph_format.space_after = Pt(3)
        st.paragraph_format.line_spacing = 1.12
        st.paragraph_format.first_line_indent = Cm(0)


def _configure_header_footer(section, chapter_label=""):
    header = section.header
    p = header.paragraphs[0]
    _clear_paragraph_content(p)
    p.alignment = WD_ALIGN_PARAGRAPH.LEFT
    p.paragraph_format.space_after = Pt(0)

    footer = section.footer
    fp = footer.paragraphs[0]
    _clear_paragraph_content(fp)
    fp.alignment = WD_ALIGN_PARAGRAPH.CENTER
    fp.paragraph_format.space_before = Pt(0)
    _set_page_field(fp)


def _add_cover(doc: Document):
    sec = doc.sections[0]
    sec.different_first_page_header_footer = True
    p = doc.add_paragraph()
    p.alignment = WD_ALIGN_PARAGRAPH.CENTER
    p.paragraph_format.space_before = Pt(136)
    p.paragraph_format.space_after = Pt(15)
    r = p.add_run(TITLE)
    _set_run_font(r, cjk=CJK_SERIF_SEMIBOLD, latin=LATIN, size=24, color=INK)

    p = doc.add_paragraph(style="Paper Subtitle")
    _set_run_font(p.add_run(SUBTITLE), cjk=CJK_SERIF_MEDIUM, size=11.5, color=INK)
    doc.add_page_break()


def _normalize_inline_spacing(text: str) -> str:
    """Keep mixed Chinese/Latin prose compact without altering code blocks."""
    text = re.sub(r"(?<=[\u3400-\u9fff])\s+(?=[\u3400-\u9fff])", "", text)
    text = re.sub(r"(?<=[\u3400-\u9fff])\s+(?=[A-Za-z0-9])", "", text)
    text = re.sub(r"(?<=[A-Za-z0-9])\s+(?=[\u3400-\u9fff])", "", text)
    return re.sub(r"[ \t]{2,}", " ", text)


def _add_front_matter(doc: Document):
    p = doc.add_paragraph()
    p.alignment = WD_ALIGN_PARAGRAPH.CENTER
    p.paragraph_format.space_after = Pt(6)
    _set_run_font(p.add_run("摘　要"), cjk=CJK_SERIF_MEDIUM, size=14)
    p = doc.add_paragraph()
    _set_run_font(p.add_run(_normalize_inline_spacing(ABSTRACT)), size=9.5)
    p.paragraph_format.first_line_indent = Cm(0.74)
    p.paragraph_format.line_spacing = 1.24
    p.paragraph_format.space_after = Pt(2)

    doc.add_page_break()
    p = doc.add_paragraph()
    p.alignment = WD_ALIGN_PARAGRAPH.CENTER
    p.paragraph_format.space_after = Pt(10)
    _set_run_font(p.add_run("目　录"), cjk=CJK_SERIF_MEDIUM, size=14)
    chapters = _compose_chapters()
    # Re-materialized after the first render of the current structure.  Zeroes
    # are accepted during the first pagination pass and replaced before the
    # final PDF is emitted.
    toc_pages = [4, 7, 10, 19, 27, 36, 44, 54, 58, 67, 72, 82, 89, 96]
    toc_rows = [
        (f"{i}　{chapter['title']}", toc_pages[i - 1])
        for i, chapter in enumerate(chapters, 1)
    ]
    for title, page in toc_rows:
        _add_toc_line(doc, title, page)
    doc.add_page_break()


def _add_body_paragraph(doc, text: str):
    # Chinese technical typography does not require an ASCII blank between a
    # CJK character and an adjacent Latin identifier.  Keeping those blanks
    # made mixed lines visibly alternate between loose and dense spacing.
    text = _normalize_inline_spacing(text)
    p = doc.add_paragraph()
    # Restrained emphasis: structured content may mark only a decisive term or
    # short conclusion with Markdown-style **...**.  Keep the same point size
    # and serif family as the surrounding prose; SemiBold supplies hierarchy
    # without producing the heavy black patches of a full Bold face.
    cursor = 0
    for match in re.finditer(r"\*\*(.+?)\*\*", text):
        if match.start() > cursor:
            _set_run_font(p.add_run(text[cursor:match.start()]))
        _set_run_font(
            p.add_run(match.group(1)),
            cjk=CJK_SERIF_SEMIBOLD,
            size=BODY_SIZE,
            bold=False,
        )
        cursor = match.end()
    if cursor < len(text):
        _set_run_font(p.add_run(text[cursor:]))
    p.alignment = WD_ALIGN_PARAGRAPH.LEFT
    p.paragraph_format.keep_together = False
    return p


def _add_bullets(doc, items: Iterable[str]):
    for item in items:
        p = doc.add_paragraph()
        p.paragraph_format.left_indent = Cm(0.65)
        p.paragraph_format.first_line_indent = Cm(-0.45)
        p.paragraph_format.space_after = Pt(1.5)
        p.paragraph_format.line_spacing = 1.2
        _set_run_font(p.add_run("•"), cjk=CJK_SERIF, size=8.0, color=INK)
        _set_run_font(p.add_run("  " + item))


def _add_h3(doc, text: str, page_break_before=False):
    p = doc.add_paragraph(style="Heading 3")
    p.paragraph_format.keep_with_next = True
    p.paragraph_format.page_break_before = page_break_before
    _set_run_font(p.add_run(text), cjk=CJK_SERIF_MEDIUM, size=H3_SIZE, color=DARK)


def _column_widths(headers: list[str], rows: list[list[str]]) -> list[float]:
    weights = []
    for i, h in enumerate(headers):
        max_len = max([len(str(h))] + [min(28, len(str(r[i]))) for r in rows])
        weights.append(max(0.8, max_len ** 0.72))
    total = sum(weights)
    return [CONTENT_W_CM * w / total for w in weights]


def _add_table(doc, spec: dict, table_no: int):
    cap = doc.add_paragraph()
    cap.alignment = WD_ALIGN_PARAGRAPH.CENTER
    cap.paragraph_format.first_line_indent = Cm(0)
    cap.paragraph_format.space_before = Pt(4)
    cap.paragraph_format.space_after = Pt(2)
    _set_keep_with_next(cap)
    _set_run_font(cap.add_run(f"表 {table_no}　{spec['caption']}"), cjk=CJK_SERIF_SEMIBOLD, size=8.5)

    headers = spec["headers"]
    rows = spec["rows"]
    table = doc.add_table(rows=1, cols=len(headers))
    widths = _column_widths(headers, rows)
    _set_table_widths(table, widths)
    # These compact tables are designed to fit on one page.  Repeating the
    # first row can make LibreOffice emit an isolated header-only page when a
    # section break follows immediately after the table.
    border_top = {"val": "single", "sz": "8", "space": "0", "color": INK}
    border_mid = {"val": "single", "sz": "4", "space": "0", "color": DARK}
    border_bottom = {"val": "single", "sz": "8", "space": "0", "color": INK}
    for i, text in enumerate(headers):
        cell = table.rows[0].cells[i]
        cell.vertical_alignment = WD_CELL_VERTICAL_ALIGNMENT.CENTER
        _set_cell_margins(cell, top=35, bottom=35, start=60, end=60)
        _set_cell_border(cell, top=border_top, bottom=border_mid)
        p = cell.paragraphs[0]
        p.alignment = WD_ALIGN_PARAGRAPH.CENTER
        p.paragraph_format.first_line_indent = Cm(0)
        p.paragraph_format.space_after = Pt(0)
        p.paragraph_format.line_spacing = 1.08
        _set_run_font(p.add_run(str(text)), cjk=CJK_SERIF_SEMIBOLD, size=7.9)
    for ridx, row in enumerate(rows):
        cells = table.add_row().cells
        for i, text in enumerate(row):
            cell = cells[i]
            cell.vertical_alignment = WD_CELL_VERTICAL_ALIGNMENT.CENTER
            _set_cell_margins(cell, top=35, bottom=35, start=60, end=60)
            _set_cell_border(cell, bottom=border_bottom if ridx == len(rows) - 1 else None)
            p = cell.paragraphs[0]
            p.paragraph_format.first_line_indent = Cm(0)
            p.paragraph_format.space_after = Pt(0)
            p.paragraph_format.line_spacing = 1.1
            p.alignment = WD_ALIGN_PARAGRAPH.CENTER if i > 0 and len(str(text)) < 22 else WD_ALIGN_PARAGRAPH.LEFT
            _set_run_font(p.add_run(str(text)), size=7.7)
    if spec.get("note"):
        p = doc.add_paragraph(style="Table Note")
        p.add_run("注：")
        _set_run_font(p.runs[0], cjk=CJK_SANS, size=NOTE_SIZE, bold=True, color=MUTED)
        _set_run_font(p.add_run(spec["note"]), size=NOTE_SIZE, color=MUTED)


def _add_callout(doc, title: str, text: str):
    p = doc.add_paragraph()
    p.paragraph_format.first_line_indent = Cm(0)
    p.paragraph_format.left_indent = Cm(0.35)
    p.paragraph_format.right_indent = Cm(0.2)
    p.paragraph_format.space_before = Pt(2)
    p.paragraph_format.space_after = Pt(2)
    p.paragraph_format.line_spacing = 1.18
    p_pr = p._p.get_or_add_pPr()
    pbdr = OxmlElement("w:pBdr")
    start = OxmlElement("w:start")
    start.set(qn("w:val"), "single")
    start.set(qn("w:sz"), "8")
    start.set(qn("w:space"), "6")
    start.set(qn("w:color"), MUTED)
    pbdr.append(start)
    p_pr.append(pbdr)
    _set_run_font(p.add_run(title + "。"), cjk=CJK_SERIF_SEMIBOLD, size=9.3, color=INK)
    _set_run_font(p.add_run(text), size=9.3)


def _add_placeholder(doc, text: str):
    p = doc.add_paragraph()
    p.paragraph_format.first_line_indent = Cm(0)
    p.paragraph_format.left_indent = Cm(0.35)
    p.paragraph_format.space_before = Pt(2)
    p.paragraph_format.space_after = Pt(2)
    p.paragraph_format.line_spacing = 1.15
    _set_run_font(p.add_run("证据状态。"), cjk=CJK_SERIF_SEMIBOLD, size=8.8, color=MUTED)
    _set_run_font(p.add_run(text), cjk=CJK_SERIF, size=8.8, italic=True, color=MUTED)


def _add_listing(doc, spec: dict, listing_no: int):
    table = doc.add_table(rows=1, cols=1)
    _set_table_widths(table, [CONTENT_W_CM])
    cell = table.cell(0, 0)
    _set_cell_shading(cell, "F5F5F3")
    _set_cell_margins(cell, top=55, bottom=65, start=110, end=110)
    _set_cell_border(
        cell,
        top={"val": "single", "sz": "4", "space": "0", "color": MID},
        bottom={"val": "single", "sz": "4", "space": "0", "color": MID},
    )
    p = cell.paragraphs[0]
    p.paragraph_format.first_line_indent = Cm(0)
    p.paragraph_format.space_after = Pt(3)
    _set_run_font(p.add_run(spec["path"]), cjk=CJK_SERIF_SEMIBOLD, latin=LATIN, size=7.3, color=MUTED)
    _set_run_font(p.add_run("　" + spec["lang"]), cjk=CJK_SERIF, latin=LATIN, size=7.3, color=MUTED)
    for i, line in enumerate(spec["lines"], 1):
        p = cell.add_paragraph()
        p.paragraph_format.first_line_indent = Cm(0)
        p.paragraph_format.space_after = Pt(0)
        p.paragraph_format.line_spacing = 1.05
        _set_run_font(p.add_run(f"{i:02d}  {line}"), cjk=CJK_SERIF, latin=MONO, size=7.7, color=INK)
    cap = doc.add_paragraph(style="Figure Caption")
    _set_run_font(cap.add_run(f"Listing {listing_no}　{spec['caption']}"), cjk=CJK_SERIF, size=CAPTION_SIZE)


def _font(size: int, bold=False, serif=False):
    if serif:
        path = SERIF_SEMIBOLD_PATH if bold else SERIF_REG_PATH
    else:
        path = SANS_BOLD_PATH if bold else SANS_REG_PATH
    return ImageFont.truetype(path, size)


def _arrow(draw, a, b, color=DARK, width=2):
    draw.line([a, b], fill="#" + color, width=width)
    x2, y2 = b
    x1, y1 = a
    import math
    ang = math.atan2(y2 - y1, x2 - x1)
    for d in (2.55, -2.55):
        p = (x2 + 11 * math.cos(ang + d), y2 + 11 * math.sin(ang + d))
        draw.line([b, p], fill="#" + color, width=width)


def _rounded_box(draw, xy, title, body=None, fill=WHITE, outline=DARK, accent=False):
    # Kept as a compatibility helper for existing figure code; the ACM-derived
    # visual system deliberately uses square, thin technical nodes.
    draw.rectangle(xy, fill="#FFFFFF", outline="#" + (ACCENT if accent else outline), width=2)
    x1, y1, x2, y2 = xy
    draw.text(((x1 + x2) / 2, y1 + 22), title, font=_font(27, True), fill="#" + INK, anchor="ma")
    if body:
        draw.multiline_text(((x1 + x2) / 2, y1 + 64), body, font=_font(21), fill="#" + MUTED,
                            anchor="ma", align="center", spacing=6)


def make_figures():
    make_technical_figures(FIG)
    return

    # Official score-detail screenshot with evaluation timestamps and BuildStorm
    # breakdown. Keep the evidence content unaltered.
    if not OFFICIAL_SCORE_DETAIL_SOURCE.is_file():
        raise FileNotFoundError(f"official score image not found: {OFFICIAL_SCORE_DETAIL_SOURCE}")
    score_src = Image.open(OFFICIAL_SCORE_DETAIL_SOURCE).convert("RGB")
    score_h = 1540
    score_w = round(score_src.width * score_h / score_src.height)
    score_src = score_src.resize((score_w, score_h), Image.Resampling.LANCZOS)
    img = Image.new("RGB", (score_w + 60, score_h + 60), "white")
    d = ImageDraw.Draw(img)
    img.paste(score_src, (30, 30))
    d.rectangle((18, 18, score_w + 42, score_h + 42), outline="#" + MID, width=2)
    img.save(FIG / "official_score_detail.png", dpi=(240, 240))

    # Official leaderboard screenshot. Preserve the source pixels and only add
    # print-safe white margins and a restrained border.
    if not OFFICIAL_RANK_SOURCE.is_file():
        raise FileNotFoundError(f"official ranking image not found: {OFFICIAL_RANK_SOURCE}")
    rank_src = Image.open(OFFICIAL_RANK_SOURCE).convert("RGB")
    rank_w = 1640
    rank_h = round(rank_src.height * rank_w / rank_src.width)
    rank_src = rank_src.resize((rank_w, rank_h), Image.Resampling.LANCZOS)
    img = Image.new("RGB", (1700, rank_h + 60), "white")
    d = ImageDraw.Draw(img)
    img.paste(rank_src, (30, 30))
    d.rectangle((18, 18, 1682, rank_h + 42), outline="#" + MID, width=2)
    img.save(FIG / "official_rank.png", dpi=(240, 240))

    # Official full-score summary.
    img = Image.new("RGB", (1700, 720), "white")
    d = ImageDraw.Draw(img)
    d.text((850, 62), "2026-07-30 官方评测：双架构满分登顶", font=_font(34, True), fill="#" + INK, anchor="mm")
    d.text((850, 170), "758.2 / 758.2", font=_font(72, True), fill="#" + ACCENT, anchor="mm")
    d.text((850, 230), "BuildStorm 360.0 / 360.0　·　CAgent 398.2 / 398.2", font=_font(27, True), fill="#" + DARK, anchor="mm")
    score_cards = [
        (110, 315, 790, 600, "RISC-V64", "BuildStorm　180.0 / 180.0\nCAgent　　 199.1 / 199.1\n架构总分　379.1 / 379.1"),
        (910, 315, 1590, 600, "LoongArch64", "BuildStorm　180.0 / 180.0\nCAgent　　 199.1 / 199.1\n架构总分　379.1 / 379.1"),
    ]
    for x1, y1, x2, y2, title, body in score_cards:
        d.rounded_rectangle((x1, y1, x2, y2), radius=18, fill="#FAFAF8", outline="#" + DARK, width=3)
        d.rectangle((x1, y1, x1 + 12, y2), fill="#" + ACCENT)
        d.text(((x1 + x2) / 2, y1 + 53), title, font=_font(31, True), fill="#" + INK, anchor="mm")
        d.multiline_text(((x1 + x2) / 2, y1 + 126), body, font=_font(25), fill="#" + DARK,
                         anchor="ma", align="center", spacing=20)
    d.text((850, 665), "评测完成时间：2026-07-30 02:48:42 +08:00", font=_font(23), fill="#" + MUTED, anchor="mm")
    img.save(FIG / "official_score.png", dpi=(240, 240))

    # 1. Phase boundary.
    img = Image.new("RGB", (1700, 520), "white")
    d = ImageDraw.Draw(img)
    boxes = [
        (60, 150, 330, 360, "官方干净 IMG", "清理旧产物\n固定 QEMU 参数"),
        (420, 150, 690, 360, "Phase1", "构建 tg-xtask\n约 446 个单元"),
        (780, 150, 1050, 360, "只读暖盘", "Cargo freshness\n哈希与克隆"),
        (1140, 150, 1410, 360, "Phase2", "执行 tg-xtask\n构建 ArceOS"),
    ]
    for i, (x1, y1, x2, y2, t, b) in enumerate(boxes):
        _rounded_box(d, (x1, y1, x2, y2), t, b, fill="FAFAF8", outline=DARK, accent=i in (1, 3))
        if i < len(boxes) - 1:
            _arrow(d, (x2 + 18, 255), (boxes[i + 1][0] - 18, 255), color=ACCENT)
    d.text((1465, 255), "完成", font=_font(26, True), fill="#" + ACCENT, anchor="lm")
    _arrow(d, (1415, 255), (1455, 255), color=ACCENT)
    d.text((850, 430), "稳定 marker 将工具准备与正式构建分离", font=_font(24), fill="#" + MUTED, anchor="ma")
    img.save(FIG / "phase_flow.png", dpi=(240, 240))

    # 2. Evidence layers.
    img = Image.new("RGB", (1700, 670), "white")
    d = ImageDraw.Draw(img)
    data = [
        (80, 90, 520, 430, "QEMU 插件", "动态指令预算\n陷入 / syscall / fault\n热点 TB 与 PC\n\n不能证明真实硬件耗时"),
        (630, 90, 1070, 430, "内核探针 / Panic", "状态机事件序列\n生命周期与计数闭合\n关键不变量\n\n不能证明零扰动墙钟"),
        (1180, 90, 1620, 430, "官方静默运行", "关闭插件与诊断\n裁决完成度与最终时间\n\n不能解释成本来源"),
    ]
    for i, (x1, y1, x2, y2, t, b) in enumerate(data):
        _rounded_box(d, (x1, y1, x2, y2), t, b, fill="F8F8F6", outline=DARK, accent=(i == 1))
    d.line((180, 530, 1520, 530), fill="#" + MID, width=2)
    d.text((850, 575), "同一提交 · 同一 IMG · 同一工作量边界 · 可追溯哈希", font=_font(22, True), fill="#" + DARK, anchor="mm")
    for x in (300, 850, 1400):
        _arrow(d, (x, 500), (x, 448), color=ACCENT)
    img.save(FIG / "evidence_layers.png", dpi=(240, 240))

    # 3. common3 pair.
    img = Image.new("RGB", (1700, 560), "white")
    d = ImageDraw.Draw(img)
    max_s = 3000
    left, right = 320, 1540
    for sec in (0, 1000, 2000, 3000):
        x = left + (right - left) * sec / max_s
        d.line((x, 420, x, 438), fill="#" + MUTED, width=2)
        d.text((x, 450), str(sec), font=_font(22), fill="#" + MUTED, anchor="ma")
    items = [("原始基线", 2735.28, SECONDARY, 190), ("common3", 1924.05, ACCENT, 315)]
    for label, val, col, y in items:
        d.text((280, y + 32), label, font=_font(28, True), fill="#" + INK, anchor="ra")
        x2 = left + (right - left) * val / max_s
        d.rectangle((left, y, x2, y + 58), fill="#" + col)
        d.text((x2 - 12, y + 29), f"{val:.2f} s", font=_font(21, True), fill="white", anchor="rm")
    d.text((930, 80), "一次同暖盘、静默、完整 191/191 的受控成对实验", font=_font(30, True), fill="#" + INK, anchor="mm")
    d.text((930, 125), "−811.23 s / −29.66%（批次整体）", font=_font(26), fill="#" + ACCENT, anchor="mm")
    img.save(FIG / "common3_bar.png", dpi=(240, 240))

    # 4. Official comparison.
    img = Image.new("RGB", (1700, 720), "white")
    d = ImageDraw.Draw(img)
    left, right = 360, 1560
    max_s = 2200
    rows = [
        ("RISC-V64 · RyOS", 1494.10, ACCENT, 165),
        ("RISC-V64 · baseline", 1616.09, SECONDARY, 260),
        ("LoongArch64 · RyOS", 1438.44, ACCENT, 405),
        ("LoongArch64 · baseline", 1985.21, SECONDARY, 500),
    ]
    for label, val, col, y in rows:
        d.text((330, y + 28), label, font=_font(25, True if "RyOS" in label else False), fill="#" + INK, anchor="ra")
        x2 = left + (right - left) * val / max_s
        d.rectangle((left, y, x2, y + 50), fill="#" + col)
        d.text((x2 - 10, y + 25), f"{val:.2f} s", font=_font(20, True), fill="white", anchor="rm")
    for sec in (0, 500, 1000, 1500, 2000):
        x = left + (right - left) * sec / max_s
        d.line((x, 590, x, 608), fill="#" + MUTED, width=2)
        d.text((x, 625), str(sec), font=_font(21), fill="#" + MUTED, anchor="ma")
    d.text((960, 70), "官方环境中的 BuildStorm timed 正式构建", font=_font(31, True), fill="#" + INK, anchor="mm")
    d.text((960, 675), "口径：仅比较用于评分的 Phase2 elapsed_s；tg-xtask 预构建不计分", font=_font(22), fill="#" + MUTED, anchor="mm")
    img.save(FIG / "official_compare.png", dpi=(240, 240))

    # 5. Full BuildStorm chain (untimed 446 tools + timed ArceOS).
    img = Image.new("RGB", (1700, 760), "white")
    d = ImageDraw.Draw(img)
    left, right = 375, 1580
    max_s = 6200
    full_rows = [
        ("RISC-V64 · RyOS", 2984.00, 1494.10, ACCENT, 165),
        ("RISC-V64 · Linux", 3507.00, 1616.09, SECONDARY, 260),
        ("LoongArch64 · RyOS", 2734.00, 1438.44, ACCENT, 420),
        ("LoongArch64 · Linux", 3885.00, 1985.21, SECONDARY, 515),
    ]
    for label, pre, timed, col, y in full_rows:
        d.text((345, y + 28), label, font=_font(24, "RyOS" in label), fill="#" + INK, anchor="ra")
        x_mid = left + (right - left) * pre / max_s
        x_end = left + (right - left) * (pre + timed) / max_s
        d.rectangle((left, y, x_end, y + 50), fill="#" + LIGHT, outline="#" + col, width=2)
        d.rectangle((left, y, x_mid, y + 50), fill="#" + col)
        d.text((x_mid - 10, y + 25), f"446 工具 {pre:.0f} s", font=_font(19, True), fill="white", anchor="rm")
        d.text((x_end - 10, y + 25), f"+ {timed:.2f} s", font=_font(19, True), fill="#" + INK, anchor="rm")
    for sec in (0, 1000, 2000, 3000, 4000, 5000, 6000):
        x = left + (right - left) * sec / max_s
        d.line((x, 610, x, 628), fill="#" + MUTED, width=2)
        d.text((x, 646), str(sec), font=_font(20), fill="#" + MUTED, anchor="ma")
    d.text((975, 66), "官方环境中的 BuildStorm 完整链路", font=_font(31, True), fill="#" + INK, anchor="mm")
    d.text((975, 110), "实色：446 工具预构建（untimed）　浅色：ArceOS 正式构建（timed）", font=_font(22), fill="#" + MUTED, anchor="mm")
    d.text((975, 710), "RV 全链路 −12.59%；LA −28.92%；双架构合计 −21.31%", font=_font(22, True), fill="#" + ACCENT, anchor="mm")
    img.save(FIG / "full_chain_compare.png", dpi=(240, 240))

    # 6. Cargo lifecycle.
    img = Image.new("RGB", (1700, 650), "white")
    d = ImageDraw.Draw(img)
    labels = [
        ("Cargo", "fork"),
        ("rustc", "exec"),
        ("地址空间", "mmap / COW"),
        ("文件页", "fault / cache"),
        ("同步", "futex / epoll"),
        ("linker", "read / write"),
        ("退出", "exit / wait"),
    ]
    xs = [80, 315, 550, 785, 1020, 1255, 1490]
    for i, ((title, body), x) in enumerate(zip(labels, xs)):
        _rounded_box(d, (x, 180, x + 170, 355), title, body, fill="FAFAF8", outline=DARK, accent=i in (2, 6))
        if i < len(labels) - 1:
            _arrow(d, (x + 178, 267), (xs[i + 1] - 10, 267), color=ACCENT)
    d.text((850, 75), "题目二的进程—内存—存储连续链", font=_font(31, True), fill="#" + INK, anchor="mm")
    d.line((250, 475, 1450, 475), fill="#" + MID, width=2)
    d.text((850, 520), "任何生命周期缺口都会在数百个并发单元后放大；任何固定税也会被数百万次事件放大", font=_font(20), fill="#" + DARK, anchor="mm")
    img.save(FIG / "cargo_lifecycle.png", dpi=(240, 240))

    # 7. Architecture layers.
    img = Image.new("RGB", (1700, 760), "white")
    d = ImageDraw.Draw(img)
    layers = [
        (130, 85, 1570, 180, "glibc 用户态与真实构建负载", "fork / exec / mmap / futex / VFS / network", ACCENT),
        (130, 220, 1570, 325, "Linux 兼容语义层", "syscall · signal · process · IPC · POSIX time", DARK),
        (130, 365, 1570, 500, "异步内核机制层", "executor · VM · page cache · VFS · TCP/IP · drivers", ACCENT),
        (130, 540, 1570, 665, "双架构 HAL", "RISC-V64: Sv39 / SBI / PLIC　　LoongArch64: DMW / CSR / EIOINTC", DARK),
    ]
    for x1, y1, x2, y2, title, body, col in layers:
        d.rectangle((x1, y1, x2, y2), fill="#FFFFFF", outline="#" + col, width=2)
        d.text((850, y1 + 32), title, font=_font(24, True), fill="#" + INK, anchor="mm")
        d.text((850, y1 + 70), body, font=_font(18), fill="#" + MUTED, anchor="mm")
    img.save(FIG / "architecture_layers.png", dpi=(240, 240))

    # 8. Boot sequence.
    img = Image.new("RGB", (1700, 650), "white")
    d = ImageDraw.Draw(img)
    steps = [
        ("固件入口", "BSP 选主"),
        ("早期内存", "堆 / 帧 / 页表"),
        ("内核服务", "trap / device / FS / net"),
        ("发布共享状态", "Release BOOT_READY"),
        ("副核上线", "Acquire + per-CPU init"),
        ("统一执行器", "ONLINE CPUs"),
    ]
    x = 55
    for i, (t, b) in enumerate(steps):
        _rounded_box(d, (x, 205, x + 225, 390), t, b, fill="FAFAF8", outline=DARK, accent=i in (0, 3, 5))
        if i < len(steps) - 1:
            _arrow(d, (x + 238, 297), (x + 278, 297), color=ACCENT)
        x += 275
    d.text((850, 85), "从固件入口到所有在线 CPU 进入执行器", font=_font(31, True), fill="#" + INK, anchor="mm")
    d.text((850, 500), "共享对象先发布；CPU 完成本地初始化后才进入 online mask", font=_font(25, True), fill="#" + ACCENT, anchor="mm")
    img.save(FIG / "boot_sequence.png", dpi=(240, 240))

    # 9. Syscall end-to-end path.
    img = Image.new("RGB", (1700, 620), "white")
    d = ImageDraw.Draw(img)
    labels = [
        ("用户指令", "ecall/syscall"),
        ("HAL trap", "保存现场/分类"),
        ("系统调用 Future", "参数与权限"),
        ("异步等待", "I/O/futex/timer"),
        ("统一返回门", "signal/exit/context"),
        ("用户态", "恢复执行"),
    ]
    xs = [55, 320, 585, 850, 1115, 1380]
    for i, ((t, b), x) in enumerate(zip(labels, xs)):
        _rounded_box(d, (x, 190, x + 210, 365), t, b, fill="FAFAF8", outline=DARK, accent=i in (2, 4))
        if i < len(labels) - 1:
            _arrow(d, (x + 220, 278), (xs[i + 1] - 10, 278), color=ACCENT)
    d.text((850, 80), "一次用户请求的端到端路径", font=_font(31, True), fill="#" + INK, anchor="mm")
    d.text((850, 475), "Pending 必须先登记能够改变条件的 Waker；Ready 后仍需经过统一返回门", font=_font(24), fill="#" + MUTED, anchor="mm")
    img.save(FIG / "syscall_path.png", dpi=(240, 240))

    # 10. Exit protocol.
    img = Image.new("RGB", (1700, 690), "white")
    d = ImageDraw.Draw(img)
    stages = [
        ("线程开始退出", "alive -= 1\ninflight += 1"),
        ("线程资源清理", "robust/file/VM"),
        ("进程 owner 收尾", "process_cleanup_done"),
        ("清理完成", "inflight -= 1"),
        ("唯一发布", "Zombie / SIGCHLD"),
    ]
    xs = [65, 380, 695, 1010, 1325]
    for i, ((t, b), x) in enumerate(zip(stages, xs)):
        _rounded_box(d, (x, 190, x + 250, 390), t, b, fill="FAFAF8", outline=DARK, accent=i in (0, 4))
        if i < len(stages) - 1:
            _arrow(d, (x + 260, 290), (xs[i + 1] - 10, 290), color=ACCENT)
    d.line((310, 505, 1390, 505), fill="#" + MID, width=2)
    d.text((850, 550), "发布门：alive == 0  &&  inflight == 0  &&  process_cleanup_done", font=_font(21, True), fill="#" + DARK, anchor="mm")
    d.text((850, 75), "ThreadSet 两阶段退出与唯一可回收状态", font=_font(31, True), fill="#" + INK, anchor="mm")
    img.save(FIG / "exit_protocol.png", dpi=(240, 240))

    # 11. Page cache single-flight.
    img = Image.new("RGB", (1700, 690), "white")
    d = ImageDraw.Draw(img)
    _rounded_box(d, (95, 205, 390, 405), "并发 cache miss", "多个 CPU\n同一 inode/page", fill="FAFAF8", outline=DARK, accent=True)
    _rounded_box(d, (540, 125, 850, 325), "Leader", "安装 placeholder\n执行唯一 I/O", fill="FAFAF8", outline=DARK, accent=True)
    _rounded_box(d, (540, 390, 850, 590), "Followers", "等待 ready/failed\n醒来后重新检查", fill="FAFAF8", outline=DARK)
    _rounded_box(d, (1010, 205, 1315, 405), "发布结果", "ready 或 failed\n唤醒全部 waiter", fill="FAFAF8", outline=DARK, accent=True)
    _rounded_box(d, (1410, 205, 1630, 405), "缓存权威页", "read/write/mmap\n共享同一 Page", fill="FAFAF8", outline=DARK)
    _arrow(d, (405, 305), (520, 225), color=ACCENT)
    _arrow(d, (405, 305), (520, 490), color=ACCENT)
    _arrow(d, (865, 225), (990, 305), color=ACCENT)
    _arrow(d, (865, 490), (990, 340), color=ACCENT)
    _arrow(d, (1330, 305), (1390, 305), color=ACCENT)
    d.text((850, 65), "FilePageCache single-flight：成功、失败与取消都必须闭合", font=_font(30, True), fill="#" + INK, anchor="mm")
    img.save(FIG / "singleflight_protocol.png", dpi=(240, 240))

    # 12. Workload costs.
    img = Image.new("RGB", (1700, 690), "white")
    d = ImageDraw.Draw(img)
    labels = [
        ("进程", "fork / exec / exit"),
        ("内存", "mmap / COW / fault"),
        ("同步", "futex / pipe / epoll"),
        ("存储", "page cache / ext4 / block"),
        ("调度", "wake / steal / timer"),
    ]
    for i, (t, b) in enumerate(labels):
        x = 80 + i * 320
        _rounded_box(d, (x, 190, x + 255, 390), t, b, fill="FAFAF8", outline=DARK, accent=i in (0, 1, 3))
    d.text((850, 70), "Cargo/ArceOS 构建把五类内核成本连续放大", font=_font(31, True), fill="#" + INK, anchor="mm")
    d.line((180, 505, 1520, 505), fill="#" + MID, width=2)
    d.text((850, 550), "1.220 T 客体指令 · 269.336 B 内核指令 · 3.020 M syscall · 4.127 M fault", font=_font(20, True), fill="#" + DARK, anchor="mm")
    img.save(FIG / "workload_costs.png", dpi=(240, 240))

    # 13. Page fault classification.
    img = Image.new("RGB", (1700, 700), "white")
    d = ImageDraw.Draw(img)
    _rounded_box(d, (80, 220, 350, 415), "访问异常", "VMA 合法性\n读/写/执行", fill="FAFAF8", outline=DARK, accent=True)
    branches = [
        (500, 80, "匿名读", "共享零页"),
        (500, 235, "匿名写", "分配清零页"),
        (500, 390, "COW 写", "复制或原地提权"),
        (500, 545, "文件页", "FilePageCache"),
    ]
    for x, y, t, b in branches:
        _rounded_box(d, (x, y, x + 310, y + 120), t, b, fill="FAFAF8", outline=DARK, accent=t in ("COW 写", "文件页"))
        _arrow(d, (365, 317), (480, y + 60), color=ACCENT)
    _rounded_box(d, (1030, 220, 1350, 415), "安装 PTE", "权限 / dirty\n发布写入", fill="FAFAF8", outline=DARK, accent=True)
    _rounded_box(d, (1420, 220, 1635, 415), "失效协议", "新叶快路\n旧叶 shootdown", fill="FAFAF8", outline=DARK)
    for _, y, _, _ in branches:
        _arrow(d, (825, y + 60), (1010, 317), color=ACCENT)
    _arrow(d, (1365, 317), (1400, 317), color=ACCENT)
    d.text((850, 35), "缺页先分类，再选择页面来源与 TLB 语义", font=_font(31, True), fill="#" + INK, anchor="mm")
    img.save(FIG / "page_fault_flow.png", dpi=(240, 240))

    # 14. I/O pipeline.
    img = Image.new("RGB", (1700, 650), "white")
    d = ImageDraw.Draw(img)
    labels = [
        ("VFS / PageCache", "请求内容页"),
        ("IoRequest", "token + DMA"),
        ("virtqueue", "descriptor 发布"),
        ("设备", "异步执行"),
        ("used ring / IRQ", "唯一完成"),
        ("执行器", "wake waiter"),
    ]
    xs = [50, 320, 590, 860, 1130, 1400]
    for i, ((t, b), x) in enumerate(zip(labels, xs)):
        _rounded_box(d, (x, 190, x + 220, 380), t, b, fill="FAFAF8", outline=DARK, accent=i in (1, 4))
        if i < len(labels) - 1:
            _arrow(d, (x + 230, 285), (xs[i + 1] - 10, 285), color=ACCENT)
    d.text((850, 75), "异步块 I/O 的所有权与完成配对", font=_font(31, True), fill="#" + INK, anchor="mm")
    d.text((850, 490), "Future 取消只取消等待；硬件拥有的 DMA 与请求仍由完成路径回收", font=_font(24, True), fill="#" + ACCENT, anchor="mm")
    img.save(FIG / "io_pipeline.png", dpi=(240, 240))


FIG_CAPTIONS = dict(TECHNICAL_FIG_CAPTIONS)


def _add_figure(doc, key: str, fig_no: int):
    path = FIG / f"{key}.png"
    p = doc.add_paragraph()
    p.alignment = WD_ALIGN_PARAGRAPH.CENTER
    p.paragraph_format.first_line_indent = Cm(0)
    p.paragraph_format.space_before = Pt(3)
    p.paragraph_format.space_after = Pt(1)
    p.paragraph_format.keep_with_next = True
    p.add_run().add_picture(str(path), width=Cm(15.8))
    cap = doc.add_paragraph(style="Figure Caption")
    _set_run_font(cap.add_run(f"图 {fig_no}　{FIG_CAPTIONS[key]}"), cjk=CJK_SERIF, size=CAPTION_SIZE)


def _chapter_section(doc: Document, chapter_no: int, title: str):
    section = doc.add_section(WD_SECTION.NEW_PAGE)
    section.page_width = PAGE_W
    section.page_height = PAGE_H
    section.top_margin = MARGIN_TOP
    section.bottom_margin = MARGIN_BOTTOM
    section.left_margin = MARGIN_LEFT
    section.right_margin = MARGIN_RIGHT
    section.header_distance = HEADER_DIST
    section.footer_distance = FOOTER_DIST
    section.header.is_linked_to_previous = False
    section.footer.is_linked_to_previous = False
    _configure_header_footer(section)
    return section


def _submodule_section(doc: Document):
    section = doc.add_section(WD_SECTION.NEW_PAGE)
    section.page_width = PAGE_W
    section.page_height = PAGE_H
    section.top_margin = MARGIN_TOP
    section.bottom_margin = MARGIN_BOTTOM
    section.left_margin = MARGIN_LEFT
    section.right_margin = MARGIN_RIGHT
    section.header_distance = HEADER_DIST
    section.footer_distance = FOOTER_DIST
    section.header.is_linked_to_previous = False
    section.footer.is_linked_to_previous = False
    _configure_header_footer(section)
    return section


def _compose_chapters():
    source = {chapter["title"]: chapter for chapter in deepcopy(TECHNICAL_CHAPTERS)}
    groups = [
        (
            "RyOS 总览与最新结果",
            "本章概述内核能力、双架构评测结果、正式构建性能与源码规模。",
            ["RyOS 总览与最新结果"],
        ),
        (
            "系统架构与设计原则",
            "本章说明模块分层、状态所有权、请求完成路径与全系统关键不变量。",
            ["系统架构与设计原则"],
        ),
        (
            "启动、硬件抽象与双架构实现",
            "本章说明从固件入口到多核上线的过程，以及 RISC-V64 与 LoongArch64 的架构事实。",
            ["启动与多核上线", "硬件抽象层与双架构边界",
             "LoongArch64 异常与地址翻译", "LoongArch64 设备与扩展上下文"],
        ),
        (
            "异步执行、调度与进程管理",
            "本章从执行器、调度器和进程生命周期三个层次说明任务如何运行、等待、迁移和回收。",
            ["异步执行器", "多核调度", "进程、线程与生命周期"],
        ),
        (
            "Linux 用户态兼容、同步与信号",
            "本章集中说明 Linux ABI、ELF、系统调用、同步原语、信号及用户态兼容边界。",
            ["系统调用、ELF 与 Linux ABI", "同步原语、信号与进程间通信",
             "Linux 用户态兼容与覆盖边界"],
        ),
        (
            "内存管理与跨核地址一致性",
            "本章覆盖地址空间、物理页、内核堆、COW、ASID 与同步 TLB 失效协议。",
            ["虚拟内存与地址空间", "物理内存、内核堆与页面生命周期",
             "ASID 与跨核 TLB 一致性"],
        ),
        (
            "文件系统、页缓存与块设备",
            "本章说明文件对象、ext4、页缓存、文件映射以及 VirtIO 块 I/O 的完整所有权链。",
            ["VFS 与文件对象", "页缓存与文件映射", "ext4 文件系统",
             "VirtIO 块设备与 DMA"],
        ),
        (
            "网络、中断与时间",
            "本章集中说明网络协议栈、套接字、中断入口、IPI、时钟和定时等待。",
            ["网络协议栈与套接字", "中断、时间与每核事件"],
        ),
        (
            "Rust 并发正确性与源码分析",
            "本章以所有权、原子发布、取消安全和关键状态机为主线解释内核正确性。",
            ["Rust 所有权与取消安全", "原子顺序与失败边界",
             "退出、页缓存与 COW 正确性协议", "在线核事实与卡死诊断",
             "关键路径源码走读"],
        ),
        (
            "最新实现收口与双架构验证",
            "本章说明当前提交中新进入主线的性能与正确性修改及其验证边界。",
            ["最新实现收口与双架构验证"],
        ),
        (
            "关键优化案例与正负 A/B",
            "本章沿现象、动态规模、源码根因、实现与反证复盘关键优化案例。",
            ["关键优化案例与正负 A/B"],
        ),
        (
            "动态观测与性能评估",
            "本章说明探针、QEMU 插件、阶段边界、动态指令归因与性能评估方法。",
            ["内核探针与不变量观测", "QEMU 插件与动态指令归因", "性能评估"],
        ),
        (
            "构建、验证与数据结构参考",
            "本章给出构建验证流程，以及核心对象的字段和生命周期参考。",
            ["构建、配置与验证", "术语、模块与源码索引",
             "进程与内存对象参考", "I/O、等待与架构对象参考"],
        ),
        (
            "结论",
            "本章总结 RyOS 的设计取舍、双架构实现和开源原则。",
            ["结论"],
        ),
    ]
    merged = []
    used = set()
    for group_title, group_intro, members in groups:
        grouped_sections = []
        if len(members) == 1 and members[0] == group_title:
            chapter = source[group_title]
            used.add(group_title)
            for section_index, section in enumerate(chapter["sections"]):
                grouped_sections.append({
                    "title": section["title"],
                    "blocks": deepcopy(section["blocks"]),
                    "page_break_before": section.get("page_break_before", False),
                })
            merged.append({
                "title": group_title,
                "intro": group_intro,
                "sections": grouped_sections,
            })
            continue
        for member_index, member_title in enumerate(members):
            chapter = source[member_title]
            used.add(member_title)
            blocks = [("p", chapter["intro"])]
            for section in chapter["sections"]:
                blocks.append(("h3", section["title"]))
                blocks.extend(section["blocks"])
            grouped_sections.append({
                "title": chapter["title"],
                "blocks": blocks,
                "page_break_before": member_index > 0,
            })
        merged.append({
            "title": group_title,
            "intro": group_intro,
            "sections": grouped_sections,
        })
    missing = set(source) - used
    if missing:
        raise ValueError(f"ungrouped technical chapters: {sorted(missing)}")
    return merged


def _add_chapters(doc: Document):
    figure_no = 0
    table_no = 0
    listing_no = 0
    chapters = _compose_chapters()
    for ci, chapter in enumerate(chapters, 1):
        _chapter_section(doc, ci, chapter["title"])
        p = doc.add_paragraph(style="Heading 1")
        p.paragraph_format.space_before = Pt(0)
        p.paragraph_format.space_after = Pt(7)
        _set_run_font(p.add_run(f"{ci}　{chapter['title']}"), cjk=CJK_SERIF_MEDIUM, size=H1_SIZE)
        p = doc.add_paragraph(chapter["intro"])
        p.paragraph_format.first_line_indent = Cm(0)
        p.paragraph_format.space_after = Pt(4)
        for si, section in enumerate(chapter["sections"], 1):
            if section.get("page_break_before", False):
                _submodule_section(doc)
            p = doc.add_paragraph(style="Heading 2")
            _set_run_font(p.add_run(f"{ci}.{si}　{section['title']}"), cjk=CJK_SERIF_MEDIUM, size=H2_SIZE)
            for block in section["blocks"]:
                kind = block[0]
                if kind == "p":
                    _add_body_paragraph(doc, block[1])
                elif kind == "h3":
                    _add_h3(
                        doc,
                        block[1],
                        page_break_before=block[1] in {
                            "DMA、中断与设备所有权",
                            "可复现实验协议",
                        },
                    )
                elif kind == "bullets":
                    _add_bullets(doc, block[1])
                elif kind == "table":
                    table_no += 1
                    _add_table(doc, block[1], table_no)
                elif kind == "callout":
                    _add_callout(doc, block[1], block[2])
                elif kind == "placeholder":
                    _add_placeholder(doc, block[1])
                elif kind == "listing":
                    listing_no += 1
                    _add_listing(doc, block[1], listing_no)
                elif kind == "figure":
                    figure_no += 1
                    _add_figure(doc, block[1], figure_no)
                else:
                    raise ValueError(f"unknown block kind: {kind}")

def _add_evidence_appendix(doc: Document):
    sec = doc.add_section(WD_SECTION.NEW_PAGE)
    sec.header.is_linked_to_previous = False
    sec.footer.is_linked_to_previous = False
    _configure_header_footer(sec, "RyOS 技术报告 · 证据索引")
    p = doc.add_paragraph(style="Heading 1")
    p.paragraph_format.space_before = Pt(0)
    _set_run_font(p.add_run("附录 A　证据索引"), cjk=CJK_SERIF_MEDIUM, size=H1_SIZE)
    _add_body_paragraph(doc, "本索引使用工作空间相对路径。官方成绩图表已绑定 2026-07-30 最新输出；其余实验继续以提交号、SHA-256、脚本哈希和原始日志维护可追溯关系，尚未闭合的局部归因保持明确占位。")
    spec = {
        "caption": "正文主要证据原件",
        "headers": ["证据编号", "相对路径", "用途"],
        "rows": [[eid, path, use] for eid, path, use in EVIDENCE],
        "note": "工作空间根目录为 /Users/chen/Desktop/工作空间。"
    }
    _add_table(doc, spec, 999)

    p = doc.add_paragraph(style="Heading 2")
    _set_run_font(p.add_run("A.1　构建与版式复现"), cjk=CJK_SERIF_MEDIUM, size=H2_SIZE)
    _add_listing(doc, {
        "path": "docs/techdoc-v2 · 构建命令",
        "lang": "Shell",
        "lines": [
            "python3 docs/techdoc-v2/build.py",
            "python3 docs/techdoc-v2/render_with_fonts.py docs/build-v2/RyOS技术文档-官方满分论文版.docx \\",
            "    --output_dir docs/techdoc-v2/rendered --emit_pdf",
        ],
        "caption": "技术文档的可重复构建入口"
    }, 999)

    p = doc.add_paragraph(style="Heading 2")
    _set_run_font(p.add_run("A.2　版式 token"), cjk=CJK_SERIF_MEDIUM, size=H2_SIZE)
    token_rows = [
        ["参考风格", "copy.pdf / ACM acmart", "连续流、紧凑段落、功能性图表"],
        ["命名覆盖", "academic_acm_adapted_v1", "A4 单栏中文技术论文适配"],
        ["页面", "A4；上20/下19/左22/右20 mm", "正文宽 168 mm"],
        ["正文", "Noto Serif CJK SC 10.0 pt；1.18 倍", "段后 0.8 pt，首行 0.74 cm"],
        ["标题", "Noto Serif CJK SC Medium", "15/11.4/10 pt，无装饰横线"],
        ["表格", "紧凑三线表；固定 DXA 几何", "单元格 7.7–7.9 pt"],
        ["代码", "Menlo 7.7 pt", "浅灰底、上下细线"],
        ["色彩", "黑/灰 + 数据蓝/橙", "颜色仅用于数据区分"],
    ]
    _add_table(doc, {"caption": "academic_acm_adapted_v1 版式 token", "headers": ["项目", "值", "用途"], "rows": token_rows}, 1000)


def _lint_source():
    def flatten(value):
        if isinstance(value, str):
            yield value
        elif isinstance(value, (list, tuple)):
            for item in value:
                yield from flatten(item)
        elif isinstance(value, dict):
            for item in value.values():
                yield from flatten(item)

    source = "\n".join(flatten([TITLE, SUBTITLE, ABSTRACT, TECHNICAL_CHAPTERS]))
    banned = [
        "排行榜",
        "队伍",
        "烟台南山学院",
        "T202612332999758",
        "证据驱动",
        "用户提出",
        "用户否定",
        "用户认为",
        "对话记忆",
        "Codex",
        "Claude",
        "智能体",
        "agent 审查",
    ]
    hits = [term for term in banned if term in source]
    if hits:
        raise SystemExit("Author-voice lint failed: " + ", ".join(hits))


def _sha256(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        for chunk in iter(lambda: f.read(1024 * 1024), b""):
            h.update(chunk)
    return h.hexdigest()


def build():
    _lint_source()
    make_figures()
    doc = Document()
    _style_doc(doc)
    _configure_header_footer(doc.sections[0])
    _set_update_fields(doc)
    core = doc.core_properties
    core.title = TITLE
    core.subject = SUBTITLE
    core.author = AUTHOR
    core.comments = "RyOS 异步多核操作系统技术文档。"

    _add_cover(doc)
    _add_front_matter(doc)
    _add_chapters(doc)

    out_path = OUT / "RyOS技术文档-异步多核操作系统设计与实现.docx"
    doc.save(out_path)
    sha = _sha256(out_path)
    (OUT / "SHA256SUMS.txt").write_text(f"{sha}  {out_path.name}\n", encoding="utf-8")
    print(out_path)
    print(f"sha256={sha}")


if __name__ == "__main__":
    build()

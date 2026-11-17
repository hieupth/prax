#!/usr/bin/env python3
"""Render a single-file static HTML report for prax gate notifications.

Everything inline: CSS in <style>, logs in <pre>, images embedded as
base64 data URIs. No external references of any kind.

Usage:
  render_report.py --title "Gate 1" --out report.html \
      [--section "Name" --log file.log]... [--png img.png --caption "…"]...
  …or pipe one log on stdin:  cargo test … | render_report.py --title T --out O
"""
import argparse
import base64
import html
import pathlib
import sys


def read_log(source: str) -> str:
    return sys.stdin.read() if source == "-" else pathlib.Path(source).read_text(errors="replace")


def png_data_uri(path: str) -> str:
    data = base64.b64encode(pathlib.Path(path).read_bytes()).decode()
    return f"data:image/png;base64,{data}"


def main() -> None:
    ap = argparse.ArgumentParser()
    ap.add_argument("--title", required=True)
    ap.add_argument("--out", required=True)
    ap.add_argument("--section", action="append", default=[], help="section name; pairs with --log")
    ap.add_argument("--log", action="append", default=[], help="log file path or - for stdin")
    ap.add_argument("--png", action="append", default=[], help="png path to embed base64")
    ap.add_argument("--caption", action="append", default=[])
    args = ap.parse_args()

    sections = []
    if args.log and not args.section:
        args.section = ["Log"] * len(args.log)
    for name, log in zip(args.section + ["Log"] * max(0, len(args.log) - len(args.section)), args.log):
        sections.append(f"<h2>{html.escape(name)}</h2><pre>{html.escape(read_log(log))}</pre>")
    if not sections and not sys.stdin.isatty():
        sections.append(f"<h2>Log</h2><pre>{html.escape(sys.stdin.read())}</pre>")

    images = []
    for i, png in enumerate(args.png):
        cap = args.caption[i] if i < len(args.caption) else png
        images.append(
            f'<figure><img src="{png_data_uri(png)}" alt="{html.escape(cap)}">'
            f"<figcaption>{html.escape(cap)}</figcaption></figure>"
        )

    doc = f"""<!doctype html>
<html lang="vi"><head><meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>{html.escape(args.title)}</title>
<style>
  :root {{ color-scheme: dark; }}
  body {{ margin: 0; font: 14px/1.5 -apple-system, "Segoe UI", Roboto, sans-serif;
         background: #0f1117; color: #d6d9e0; padding: 24px; }}
  h1 {{ font-size: 20px; margin: 0 0 4px; color: #f3f5f9; }}
  .meta {{ color: #8b93a7; font-size: 12px; margin-bottom: 20px; }}
  h2 {{ font-size: 15px; color: #9fb3e8; margin: 24px 0 8px; }}
  pre {{ background: #161a23; border: 1px solid #232937; border-radius: 8px;
        padding: 12px; overflow-x: auto; font: 12px/1.45 ui-monospace, monospace;
        color: #c8d0dd; white-space: pre-wrap; }}
  figure {{ margin: 16px 0; }} img {{ max-width: 100%; border: 1px solid #232937;
        border-radius: 8px; image-rendering: pixelated; }}
  figcaption {{ color: #8b93a7; font-size: 12px; margin-top: 4px; }}
</style></head><body>
<h1>{html.escape(args.title)}</h1>
<div class="meta">prax · single-file static report · generated locally</div>
{''.join(sections)}
{''.join(images)}
</body></html>"""
    pathlib.Path(args.out).write_text(doc)
    print(f"wrote {args.out} ({pathlib.Path(args.out).stat().st_size} bytes)")


if __name__ == "__main__":
    main()

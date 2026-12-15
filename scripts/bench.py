#!/usr/bin/env python3
"""Inputs and pairing for the G0 and G5 measurements (docs/report.md).

  bench.py kotlin <out.kt> <lines>     a Kotlin file of that many lines (data classes, strings)
  bench.py longline <out.kt> <bytes>   a Kotlin file with one line of about that many bytes
  bench.py tree <dir> <files>          a 50-module Gradle-shaped tree of Kotlin files; one holds
                                       `needleUnique`
  bench.py pair <log>                  pair each `bench key|page <ms>` line of
                                       `kiln-app --bench-type` with the next `frame duration:`
                                       line gpui prints under GPUI_MEASUREMENTS=1; print p50..max
"""
import os
import re
import sys


def kotlin(out, target):
    lines = ["package dev.kiln.bench", "", "import android.util.Log", "import kotlin.math.max", ""]
    c = 0
    while len(lines) < target - 12:
        lines += [
            f"/** Widget number {c}: holds a counter and a label. */",
            f'data class Widget{c}(val id: Int, var label: String = "w{c}") {{',
            f"    private var count = {c} // starts at its index",
            "    fun bump(by: Int): Int {",
            "        count = max(count + by, 0)",
            f'        if (count > {c * 3 + 7}) Log.i("Widget", "over: $label $count")',
            "        return count",
            "    }",
            "    fun render(): String = when (count % 3) {",
            '        0 -> "zero ${label}"',
            "        1 -> label.uppercase()",
            f'        else -> listOf(id, count, {c}).joinToString(",")',
            "    }",
            "}",
            "",
        ]
        c += 1
    while len(lines) < target:
        lines.append("// end")
    open(out, "w").write("\n".join(lines[:target]) + "\n")


def longline(out, n):
    items, size = [], 0
    while size < n:
        items.append(f'"item{len(items)}"')
        size += len(items[-1]) + 2
    open(out, "w").write("package bench\n\nobject Long {\n    val all = listOf(" + ", ".join(items) + ")\n    fun size() = all.size\n}\n")


def tree(root, n):
    os.makedirs(root, exist_ok=True)
    open(os.path.join(root, "settings.gradle.kts"), "w").write('rootProject.name = "big"\n')
    for i in range(n):
        d = os.path.join(root, f"mod{i % 50}", "src/main/kotlin/dev/kiln/big", f"p{i // 500}")
        os.makedirs(d, exist_ok=True)
        body = [f"package dev.kiln.big.p{i // 500}", "", "import android.util.Log", ""]
        for j in range(4):
            body += [f"class Thing{i}x{j}(val id: Int) {{", f"    fun run{j}(n: Int): Int {{",
                     f'        Log.i("Big", "run {i} {j} $n")', "        var acc = 0",
                     "        for (k in 0 until n) acc += k * id", "        return acc", "    }",
                     f'    override fun toString() = "Thing{i}x{j}($id)"', "}", ""]
        if i == n // 2:
            body.append("val needleUnique = 42")
        open(os.path.join(d, f"Thing{i}.kt"), "w").write("\n".join(body) + "\n")


def ms(s):
    m = re.match(r"([\d.]+)(ns|µs|us|ms|s)$", s.strip())
    return float(m.group(1)) * {"ns": 1e-6, "µs": 1e-3, "us": 1e-3, "ms": 1, "s": 1e3}[m.group(2)]


def pct(v):
    v = sorted(v)
    at = lambda p: v[round((len(v) - 1) * p)]
    return f"p50 {at(.5):.2f} p95 {at(.95):.2f} p99 {at(.99):.2f} max {v[-1]:.2f} ms (n={len(v)})"


def pair(log):
    rows, frames, pending = {"key": [], "page": []}, [], None
    for line in open(log, encoding="utf-8", errors="replace"):
        if line.startswith("frame duration:"):
            f = ms(line.split(":", 1)[1])
            frames.append(f)
            if pending:
                rows[pending[0]].append((pending[1], f))
                pending = None
        elif "kiln-app: bench " in line:
            k, v = line.split("bench ")[1].split()[:2]
            pending = (k, float(v))
    print("all frames  ", pct(frames))
    for k, r in rows.items():
        if r:
            print(f"{k} handler  ", pct([a for a, _ in r]))
            print(f"{k} frame    ", pct([b for _, b in r]))
            print(f"{k} total    ", pct([a + b for a, b in r]))


if __name__ == "__main__":
    cmd, args = sys.argv[1], sys.argv[2:]
    if cmd == "pair":
        pair(args[0])
    else:
        {"kotlin": kotlin, "longline": longline, "tree": tree}[cmd](args[0], int(args[1]))

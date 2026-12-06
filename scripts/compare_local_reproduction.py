#!/usr/bin/env python3
"""Compare local macOS reproduction outputs against the user's three tables.

This script only reads completed measurements; it never runs a benchmark.
Ratios for costs are local / paper, so time ratios above one mean slower.
"""

import argparse
import hashlib
import json
import math
from pathlib import Path
import re
from statistics import geometric_mean, median
import sys


WIDTHS = (1, 2, 4, 8, 16, 32, 64, 128)
ROOT = Path(__file__).resolve().parents[1]
COMPONENTS = ("inner-product", "hadamard", "permutation")
LABELS = {"inner-product": "Inner product", "hadamard": "Hadamard", "permutation": "Permutation"}
# Each tuple is prover_ms, proof_bytes, verifier_us, peak_rss_mib.
# Transcribed from the tables supplied in the user request, not repository logs.
PIOP_REFERENCE = {
    1: ((0.241, 488, 10.20, 3.00), (0.817, 4580, 25.33, 4.37), (13.341, 72536, 289.12, 48.00)),
    2: ((0.430, 528, 8.12, 3.06), (2.482, 2564, 48.94, 5.25), (13.673, 41016, 191.33, 49.50)),
    4: ((0.794, 560, 7.27, 4.50), (3.834, 1572, 19.24, 6.00), (15.006, 27736, 151.76, 53.25)),
    8: ((1.513, 590, 6.98, 6.75), (6.403, 1092, 11.40, 9.00), (17.656, 22456, 137.00, 60.00)),
    16: ((2.937, 620, 6.99, 12.00), (12.732, 868, 9.40, 14.76), (25.626, 20568, 135.70, 72.00)),
    32: ((5.768, 648, 7.44, 21.75), (25.474, 772, 11.52, 26.59), (49.338, 20024, 153.20, 92.25)),
    64: ((12.623, 672, 22.99, 42.00), (49.756, 740, 27.27, 50.64), (58.317, 19928, 140.90, 123.75)),
    128: ((16.009, 680, 17.01, 82.50), (47.876, 716, 25.44, 98.40), (62.061, 19888, 129.49, 162.27)),
}
SINGLE_REFERENCE = {
    "flock": {"prover_s": 10.44, "verifier_ms": 4630.80, "proof_kib": 426.49, "peak_rss_gib": 7.67},
    "mikros": {"prover_s": 12.66, "verifier_ms": 24.53, "proof_kib": 1094.30, "peak_rss_gib": 6.62},
    "mikros_excl_perm": {"prover_s": 5.33, "verifier_ms": 21.88, "proof_kib": 533.79},
}
PERMUTATION_REFERENCE = {"packed_s": 6.696, "direct_f128_s": 12.479, "speedup": 1.86}


def require(condition, message):
    if not condition:
        raise ValueError(message)


def read_json(path):
    with path.open(encoding="utf-8") as source:
        return json.load(source)


def sha256(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def compare(local, reference):
    require(type(local) in (int, float) and math.isfinite(local) and local > 0, "invalid local metric")
    return {"local": local, "paper": reference, "ratio_local_over_paper": local / reference,
            "delta_local_minus_paper": local - reference, "percent_change": (local / reference - 1) * 100}


def measured(rows):
    result = [row for row in rows if row["warmup"] is False]
    require(result, "no measured samples")
    return result


def piop_comparison(doc):
    require(doc["log_n"] == 20 and doc["threads"] == 1, "PIOP must use log_n=20 and one thread")
    timings = {(entry["component"], entry["bits"]): entry["samples"] for entry in doc["timing"]}
    rss = {(entry["component"], entry["bits"]): entry["samples"] for entry in doc["rss"]}
    expected = {(component, bits) for component in COMPONENTS for bits in WIDTHS}
    require(set(timings) == set(rss) == expected, "missing or extra PIOP cells")
    results = []
    for bits in WIDTHS:
        for index, component in enumerate(COMPONENTS):
            timed, cold = timings[component, bits], rss[component, bits]
            samples = measured(timed)
            require(len(samples) == 10 and len(timed) == 14 and len(cold) == 3,
                    f"sampling differs from paper: {component}, b={bits}")
            sizes = {row["proof_bytes"] for row in timed + cold}
            require(len(sizes) == 1, f"proof size varies: {component}, b={bits}")
            for row in timed + cold:
                if component == "permutation":
                    require(row["verified"] is True and row["transcript_match"] is True
                            and row["source_claims_checked"] == 2, "permutation validation failed")
                else:
                    require(row["authenticated"] is True, "source authentication failed")
            local = (median(row["prover_ms"] for row in samples), sizes.pop(),
                     median(row["verifier_ms"] for row in samples) * 1000,
                     median(row["prover_peak_rss_kib"] for row in cold) / 1024)
            refs = PIOP_REFERENCE[bits][index]
            result = {"component": component, "bits": bits, "kappa": 128 // bits,
                      "timing_samples": len(samples), "rss_samples": len(cold),
                      "metrics": {key: compare(actual, reference) for key, actual, reference in zip(
                          ("prover_ms", "proof_bytes", "verifier_us", "peak_rss_mib"), local, refs)}}
            results.append(result)
    return results


def single_comparison(doc):
    require(doc["log_n"] == 25 and doc["threads"] == 1 and doc["instances"] == 1,
            "Table 5 must use log_n=25, one thread and one instance")
    require(doc["circuit"] == "paired" and doc["mikros_protocol"] == "plonk", "unexpected circuit/protocol")
    reports = {report["metadata"]["system"]: report for report in doc["reports"]}
    require(set(reports) == {"flock", "mikros"}, "missing Table 5 system")
    for report in (*reports.values(), doc["direct_f128"]):
        require(all(row["verified"] is True and row["transcript_match"] is True
                    for row in report["samples"]), "single proof checks failed")
        if report["metadata"]["system"] == "flock":
            require(all(row["pcs_config_match"] is True for row in report["samples"]),
                    "FLOCK PCS configuration mismatch")
    local = {}
    for name in ("flock", "mikros"):
        rows = measured(reports[name]["samples"])
        local[name] = {"prover_s": median(row["times"]["prover_ms"] for row in rows) / 1000,
                       "verifier_ms": median(row["verify_ms"] for row in rows),
                       "proof_kib": median(row["proof_bytes"] for row in rows) / 1024,
                       "peak_rss_gib": reports[name]["peak_rss_kib"] / (1 << 20)}
    packed = measured(reports["mikros"]["samples"])
    direct = measured(doc["direct_f128"]["samples"])
    for report in (reports["mikros"], doc["direct_f128"]):
        require(report["metadata"]["copy_grinding_enabled"] is False, "permutation grinding was enabled")
        require(all(row["copy_nonce_count"] == 0 and row["piop_grinding_ms"]["copy_ms"] == 0
                    for row in report["samples"]), "permutation grinding occurred")
    local["mikros_excl_perm"] = {}
    for key, field, divisor in (("prover_s", "prover_ms", 1000), ("verifier_ms", "verifier_ms", 1),
                                 ("proof_kib", "proof_bytes", 1024)):
        local["mikros_excl_perm"][key] = median(
            sum(row["constraint_breakdown"][part][field] for part in ("gate", "shared"))
            for row in packed) / divisor
    systems = {name: {key: compare(value, SINGLE_REFERENCE[name][key]) for key, value in metrics.items()}
               for name, metrics in local.items()}
    for name in systems:
        systems[name]["proof_kib"]["delta_bytes_approx"] = systems[name]["proof_kib"]["delta_local_minus_paper"] * 1024
    permutations = [median(row["times"]["copy_prepare_ms"] + row["times"]["copy_ms"] for row in rows) / 1000
                    for rows in (packed, direct)]
    permutation = {"packed_s": compare(permutations[0], PERMUTATION_REFERENCE["packed_s"]),
                   "direct_f128_s": compare(permutations[1], PERMUTATION_REFERENCE["direct_f128_s"]),
                   "speedup": compare(permutations[1] / permutations[0], PERMUTATION_REFERENCE["speedup"])}
    ratios = {key: {"local": local["flock"][key] / local["mikros_excl_perm"][key], "paper": ref}
              for key, ref in (("prover_s", 1.96), ("verifier_ms", 211.66), ("proof_kib", 0.80))}
    return {"systems": systems, "flock_over_mikros_excl_perm": ratios,
            "online_permutation_without_pcs": permutation,
            "sampling": {"reps": doc["reps"], "warmups": doc["warmups"]}}


def memory_snapshot(path):
    if not path.is_file():
        return {"available": False, "path": str(path)}
    raw = read_json(path)
    vm, swap = raw.get("vm_stat", {}), raw.get("swapusage", {})
    vm_text = vm.get("stdout", "")
    page_match = re.search(r"page size of (\d+) bytes", vm_text)
    counters = {key.strip('"'): int(value) for key, value in re.findall(
        r'^([^:\n]+):\s+(\d+)\.?\s*$', vm_text, re.M)}
    swap_values = {}
    for key, value, unit in re.findall(r"(total|used|free)\s*=\s*([0-9.]+)([KMGT])", swap.get("stdout", "")):
        swap_values[key + "_mib"] = float(value) * {"K": 1 / 1024, "M": 1, "G": 1024, "T": 1024**2}[unit]
    return {"available": vm.get("returncode") == 0, "path": str(path), "sha256": sha256(path),
            "captured_utc": vm.get("captured_utc"),
            "page_size_bytes": int(page_match.group(1)) if page_match else None,
            "counters": counters, "swapusage": {"raw": swap.get("stdout"), **swap_values},
            "probe_status": {"vm_stat": vm.get("returncode"), "swapusage": swap.get("returncode")}}


def memory_diagnostics(single):
    folder = Path(single["raw_directory"])
    folder = folder if folder.is_absolute() else ROOT / folder
    workers = {}
    for worker in ("mikros", "flock", "mikros-direct-f128"):
        stderr, stdout = folder / f"{worker}.stderr.txt", folder / f"{worker}.stdout.txt"
        diagnostic = {"stderr_path": str(stderr), "stdout_path": str(stdout),
                      "stderr_sha256": sha256(stderr), "stdout_sha256": sha256(stdout)}
        text = stderr.read_text(encoding="utf-8")
        for label, key in (("maximum resident set size", "peak_rss_bytes"),
                           ("peak memory footprint", "peak_memory_footprint_bytes"),
                           ("page faults", "bsd_page_faults"), ("swaps", "bsd_swaps")):
            matches = re.findall(r"^\s*(\d+)\s+" + re.escape(label) + r"\s*$", text, re.M)
            diagnostic[key] = int(matches[0]) if len(matches) == 1 else None
        records = [json.loads(line) for line in stdout.read_text(encoding="utf-8").splitlines() if line.strip()]
        diagnostic["raw_proof_validation"] = [
            {"verified": row.get("verified"), "transcript_match": row.get("transcript_match"),
             "proof_bytes": row.get("proof_bytes"), "prover_ms": row.get("times", {}).get("prover_ms"),
             "copy_prepare_ms": row.get("times", {}).get("copy_prepare_ms"),
             "copy_ms": row.get("times", {}).get("copy_ms")}
            for row in records if row.get("type") == "sample"]
        before = memory_snapshot(folder / f"{worker}.before.memory.json")
        after = memory_snapshot(folder / f"{worker}.after.memory.json")
        diagnostic.update(before=before, after=after)
        if before["available"] and after["available"]:
            page_size = before["page_size_bytes"]
            require(page_size == after["page_size_bytes"], "vm_stat page size changed")
            counters = {key: after["counters"][key] - value for key, value in before["counters"].items()
                        if key in after["counters"]}
            diagnostic["system_wide_counter_deltas"] = counters
            diagnostic["system_wide_swap_bytes"] = {
                key: counters[key] * page_size for key in ("Swapins", "Swapouts") if key in counters}
            if "used_mib" in before["swapusage"] and "used_mib" in after["swapusage"]:
                diagnostic["system_wide_swap_used_delta_mib"] = after["swapusage"]["used_mib"] - before["swapusage"]["used_mib"]
        workers[worker] = diagnostic
    return {"scope": "vm_stat and swapusage are system-wide before/after snapshots; deltas cannot all be attributed to the worker",
            "footprint_scope": "BSD time per-process peak memory footprint is a separate diagnostic, not Linux maximum RSS",
            "workers": workers}


def host_description(host):
    values = host.get("cpu_memory", {})
    def value(key):
        probe = values.get(key, {})
        return probe.get("stdout", "").strip() if probe.get("returncode") == 0 else None
    cpu, memory, cores = value("machdep.cpu.brand_string"), value("hw.memsize"), value("hw.ncpu")
    return " / ".join(item for item in (cpu, f"{int(memory) / 2**30:.0f} GiB RAM" if memory else None,
                                         f"{cores} cores" if cores else None, host.get("machine")) if item)


def size_diagnostic(primary, diagnostic):
    require(diagnostic["log_n"] == 24 and diagnostic["threads"] == 1
            and diagnostic["circuit"] == "paired" and diagnostic["mikros_protocol"] == "plonk",
            "auxiliary diagnostic must use paired PLONK log_n=24 and one thread")
    comparisons = []
    for doc in (primary, diagnostic):
        packed = next(report for report in doc["reports"] if report["metadata"]["system"] == "mikros")
        direct = doc["direct_f128"]
        values = {}
        for name, report in (("packed", packed), ("direct_f128", direct)):
            require(report["metadata"]["copy_grinding_enabled"] is False, "diagnostic grinding policy differs")
            require(all(row["verified"] is True and row["transcript_match"] is True for row in report["samples"]),
                    "diagnostic proof validation failed")
            rows = measured(report["samples"])
            values[name] = {
                "copy_prepare_s": median(row["times"]["copy_prepare_ms"] for row in rows) / 1000,
                "piop_s": median(row["times"]["copy_ms"] for row in rows) / 1000,
                "total_s": median(row["times"]["copy_prepare_ms"] + row["times"]["copy_ms"] for row in rows) / 1000,
            }
        values["direct_over_packed"] = {key: values["direct_f128"][key] / values["packed"][key]
                                         for key in ("copy_prepare_s", "piop_s", "total_s")}
        comparisons.append({"log_n": doc["log_n"], "sampling": {"reps": doc["reps"], "warmups": doc["warmups"]},
                            "permutation": values, "memory_diagnostics": memory_diagnostics(doc)})
    return {"purpose": "Auxiliary smaller-size measurement; primary Table 5 remains log_n=25",
            "interpretation": "Memory pressure affects direct F128 at log_n=25; log_n=24 also has compression. "
                              "The auxiliary result does not estimate an unpressured log_n=25 runtime.",
            "sizes": comparisons}


def cell(metric, digits=3):
    return (f"{metric['local']:,.{digits}f} / {metric['paper']:,.{digits}f} "
            f"({metric['ratio_local_over_paper']:.2f}×)")


def render(doc):
    lines = ["# 本机复现与所给论文表格的对照", "",
             "所有成本倍率均为 **本机 / 论文**：时间倍率大于 1 表示本机更慢；内存和证明大小倍率大于 1 表示本机更大。"
             "对照值来自用户粘贴的表格，未用仓库历史日志替代。", "",
             "## 实验条件与解释范围", "",
             "- 论文机器：仓库 README 记载为 Intel Xeon Gold 6342，具备 GFNI、AVX-512、VPCLMULQDQ。"
             f"本机：{host_description(doc['inputs']['single_instance'].get('host') or {})}。"
             "macOS 原生单线程运行，无 CPU affinity；调度、ISA、内存分配器与操作系统均不同。",
             "- PIOP 采用校验过的冻结论文源码和指定 nightly、bench profile，只适配 RSS 读取。"
             "每格是两个 seed 各 5 次测量、各 2 次预热；内存另取 3 个冷进程中位数。"
             "计时不含输入生成、序列化和独立 source 检查；verifier 为 transcript replay。",
             "- PIOP 峰值在 prover 返回后立即读取 Darwin getrusage，再由字节换算为 MiB；"
             "Table 5 用 BSD time 的整个进程峰值，含离线准备与验证。两类内存各对齐对应原表的测量时点，"
             "但 Darwin/Linux 的 RSS 计量和运行时开销不同，内存差不能全归于协议。",
             f"- Table 5 使用 release profile，N=2²⁵ 个真正 AND/XOR gates，{doc['single_instance']['sampling']['reps']} 次测量、"
             f"{doc['single_instance']['sampling']['warmups']} 次预热。FLOCK 为 native public-CSC R1CS + Ligerito Fast skip-7；"
             "Mikros 为 binary PLONK + additive FRI。相同电路下 FLOCK 有 4N R1CS rows，Mikros 有 N gate rows 与 4N copy positions。",
             "- Table 5 的“Mikros excl. perm.”同时扣除 copy preparation、permutation PIOP 和整个 public PCS opening；"
             "该 opening 还认证共享 selector 数据。剩余包含 witness PCS 和 joint opening reduction。",
             "- Table 5 对照时间、大小、内存仅给出小数点后两位，比例及字节差含舍入误差；"
             "其 proof KiB 换算的对照字节误差约 ±5.12 B。PIOP 对照的整数 proof bytes 可精确比较。", "",
             "## PIOP：N=2²⁰", "",
             "单元格格式为 本机 / 论文（倍率）；proof 为 本机 / 论文（差值 B）。", "",
             "| 位宽 | κ | 组件 | Prover (ms) | Proof (B) | Verifier (μs) | Peak RSS (MiB) |",
             "|---:|---:|:---|---:|---:|---:|---:|"]
    for row in doc["piop"]:
        metrics = row["metrics"]
        size = metrics["proof_bytes"]
        lines.append(f"| {row['bits']} | {row['kappa']} | {LABELS[row['component']]} | "
                     f"{cell(metrics['prover_ms'])} | {size['local']:,} / {size['paper']:,} "
                     f"({size['delta_local_minus_paper']:+,} B) | {cell(metrics['verifier_us'], 2)} | "
                     f"{cell(metrics['peak_rss_mib'], 2)} |")
    lines += ["", "各组件倍率概览（8 个位宽的几何平均；范围为最小至最大）：", "",
              "| 组件 | Prover 倍率：几何平均（范围） | Verifier 倍率：几何平均（范围） | Proof bytes 精确一致 |",
              "|:---|---:|---:|---:|"]
    for component, row in doc["summary"]["piop_components"].items():
        def ratios(key):
            values = row[key]
            return f"{values['geometric_mean']:.2f}× ({values['min']:.2f}–{values['max']:.2f}×)"
        lines.append(f"| {LABELS[component]} | {ratios('prover_ratio')} | {ratios('verifier_ratio')} | {row['exact_proof_sizes']}/8 |")
    lines += ["", "## Table 5：单实例 N=2²⁵", "",
              "单元格为 本机 / 论文（倍率）。", "",
              "| 指标 | FLOCK | Mikros | Mikros excl. perm. |",
              "|:---|---:|---:|---:|"]
    systems = doc["single_instance"]["systems"]
    for label, key, digits in (("Prover (s)", "prover_s", 3), ("Verifier (ms)", "verifier_ms", 2),
                               ("Proof (KiB)", "proof_kib", 2), ("Peak RSS (GiB)", "peak_rss_gib", 2)):
        cells = [cell(systems[name][key], digits) if key in systems[name] else "—"
                 for name in ("flock", "mikros", "mikros_excl_perm")]
        lines.append("| " + " | ".join([label, *cells]) + " |")
    lines += ["", "| 系统 | Proof 大小差值（本机 − 论文，B；对照含舍入误差） |",
              "|:---|---:|"]
    for name, label in (("flock", "FLOCK"), ("mikros", "Mikros"), ("mikros_excl_perm", "Mikros excl. perm.")):
        lines.append(f"| {label} | {systems[name]['proof_kib']['delta_bytes_approx']:+,.2f} |")
    lines += ["", "| FLOCK / Mikros excl. perm. | 本机 | 论文 |", "|:---|---:|---:|"]
    for key, label in (("prover_s", "Prover time"), ("verifier_ms", "Verifier time"), ("proof_kib", "Proof size")):
        row = doc["single_instance"]["flock_over_mikros_excl_perm"][key]
        lines.append(f"| {label} | {row['local']:.2f}× | {row['paper']:.2f}× |")
    perm = doc["single_instance"]["online_permutation_without_pcs"]
    lines += ["", "## 在线 permutation：排除 PCS", "",
              "两个模式使用相同 32 位标签和 analytic public-label evaluation，禁用 permutation grinding。"
              "耗时为 online copy preparation + PIOP（包含 terminal evaluation），排除 PCS 与 joint opening reduction。", "",
              "| 指标 | 本机 / 论文（倍率） |", "|:---|---:|",
              f"| Packed κ=4 (s) | {cell(perm['packed_s'])} |",
              f"| Direct F128 κ=1 (s) | {cell(perm['direct_f128_s'])} |",
              f"| Direct / packed 加速比 | {perm['speedup']['local']:.2f}× / {perm['speedup']['paper']:.2f}× |", "",
              "## Table 5 的内存压力诊断", "",
              "正式复跑与论文一样，每个 worker 只测一个冷样本；这些数值不能描述运行间方差，"
              "packed/direct 先后运行时的系统内存状态也不同。N=2²⁵ 的加速比包含本机内存压力的影响，"
              "不能单独解释为协议内核的稳态加速。", "",
              "下表 RSS、footprint 来自各 worker 原始 BSD time stderr；两者是不同的系统指标。"
              "RSS 较低不代表总内存需求较低，尤其在压缩与换页存在时，不能据此声称比论文或 direct 模式更省内存。", "",
              "| Worker | Peak RSS (GiB) | Peak memory footprint (GiB) | 系统 Swapins 增量（页 / GiB） | 系统 Swapouts 增量（页 / GiB） | 系统 swap used 前 → 后 (MiB) |",
              "|:---|---:|---:|---:|---:|---:|"]
    for worker, diagnostic in doc["memory_diagnostics"]["workers"].items():
        def gib(key):
            value = diagnostic.get(key)
            return f"{value / 2**30:.2f}" if value is not None else "未记录"
        def delta(key):
            pages = diagnostic.get("system_wide_counter_deltas", {}).get(key)
            byte_count = diagnostic.get("system_wide_swap_bytes", {}).get(key)
            return f"{pages:+,} / {byte_count / 2**30:+.3f}" if pages is not None and byte_count is not None else "未记录"
        before = diagnostic["before"].get("swapusage", {}).get("used_mib")
        after = diagnostic["after"].get("swapusage", {}).get("used_mib")
        swap_used = f"{before:,.2f} → {after:,.2f}" if before is not None and after is not None else "未记录"
        lines.append(f"| {worker} | {gib('peak_rss_bytes')} | {gib('peak_memory_footprint_bytes')} | "
                     f"{delta('Swapins')} | {delta('Swapouts')} | {swap_used} |")
    lines += ["", "vm_stat 和 vm.swapusage 是全系统计数，采样窗口包含其他应用活动；"
              "增量不能全部归因于相应 worker，也不能由这些快照确定换页具体发生在哪个在线阶段。"
              "BSD time 显示的 `swaps=0` 不等于 vm_stat 全系统没有换页。"
              "完整压缩/解压、页计数与原始探针状态见机器 JSON。", ""]
    if doc.get("size_diagnostic"):
        lines += ["## 辅助诊断：缩小到 N=2²⁴", "",
                  "这是额外的规模诊断，不替代上方正式 N=2²⁵ 对照。两个规模均为单线程、一个冷样本。", "",
                  "| 规模 | 模式 | Copy prepare (s) | Permutation PIOP (s) | 合计，无 PCS (s) | Direct / packed 合计比 |",
                  "|:---|:---|---:|---:|---:|---:|"]
        for diagnostic in doc["size_diagnostic"]["sizes"]:
            values = diagnostic["permutation"]
            for mode in ("packed", "direct_f128"):
                row = values[mode]
                ratio = f"{values['direct_over_packed']['total_s']:.2f}×" if mode == "direct_f128" else "—"
                lines.append(f"| 2^{diagnostic['log_n']} | {mode} | {row['copy_prepare_s']:.3f} | "
                             f"{row['piop_s']:.3f} | {row['total_s']:.3f} | {ratio} |")
        lines += ["", "| 规模 | 模式 | Peak footprint (GiB) | 系统 Swapins 增量 (GiB) | 系统 Swapouts 增量 (GiB) | 系统 Compressions 增量（页） |",
                  "|:---|:---|---:|---:|---:|---:|"]
        for diagnostic in doc["size_diagnostic"]["sizes"]:
            for worker, mode in (("mikros", "packed"), ("mikros-direct-f128", "direct_f128")):
                row = diagnostic["memory_diagnostics"]["workers"][worker]
                footprint = row.get("peak_memory_footprint_bytes")
                footprint = f"{footprint / 2**30:.2f}" if footprint is not None else "未记录"
                def swap_delta(key):
                    value = row.get("system_wide_swap_bytes", {}).get(key)
                    return f"{value / 2**30:+.3f}" if value is not None else "未记录"
                compression = row.get("system_wide_counter_deltas", {}).get("Compressions")
                compression = f"{compression:+,}" if compression is not None else "未记录"
                lines.append(f"| 2^{diagnostic['log_n']} | {mode} | {footprint} | {swap_delta('Swapins')} | "
                             f"{swap_delta('Swapouts')} | {compression} |")
        lines += ["", "N=2²⁴ 下 direct/packed 总耗时比小于 1，而 N=2²⁵ 接近 1；结合更大规模 direct 的高 footprint 与窗口内换页增量，"
                  "这些数据支持大规模内存压力显著影响 direct 的判断。压缩计数在 N=2²⁴ 窗口也会增加，"
                  "且计数覆盖全系统；不能把 N=2²⁴ 视为完全无压力、不能将其比例外推成无内存压力的 N=2²⁵ 结果，"
                  "也不能从单次顺序运行定量分离 ISA、调度和内存压力的贡献。", ""]
    lines += ["## 可追溯文件", "",
              f"- PIOP JSON：`{doc['inputs']['piop']['path']}`",
              f"- Table 5 JSON：`{doc['inputs']['single_instance']['path']}`",
              "- 原始 sample、stderr、worker/源码校验值和 RSS adapter diff 均保留在上述 JSON 指向的目录。",
              "- 后半段 lookup/相关工作段落未提供额外可对齐数值，本报告验证三张数值表；不把运行成功等同于证明所有协议主张。", ""]
    if doc["inputs"]["piop"].get("host_supplement"):
        supplement = doc["inputs"]["piop"]["host_supplement"]
        lines.insert(-2, f"- PIOP 测量后补采主机信息：`{supplement['path']}`；逐项保留失败探针状态，"
                        "不把补采视为测量期间状态；本机 CPU/RAM 配置采用正式单实例运行成功记录的主机探针。")
    if doc["inputs"].get("diagnostic"):
        lines.insert(-2, f"- N=2²⁴ 辅助诊断 JSON：`{doc['inputs']['diagnostic']['path']}`")
    return "\n".join(lines)


def summarize(rows):
    components = {}
    for component in COMPONENTS:
        selected = [row for row in rows if row["component"] == component]
        summary = {"exact_proof_sizes": sum(row["metrics"]["proof_bytes"]["delta_local_minus_paper"] == 0 for row in selected)}
        for field, name in (("prover_ms", "prover_ratio"), ("verifier_us", "verifier_ratio"), ("peak_rss_mib", "rss_ratio")):
            values = [row["metrics"][field]["ratio_local_over_paper"] for row in selected]
            summary[name] = {"geometric_mean": geometric_mean(values), "min": min(values), "max": max(values)}
        components[component] = summary
    return {"piop_components": components, "piop_exact_proof_sizes": sum(
        row["metrics"]["proof_bytes"]["delta_local_minus_paper"] == 0 for row in rows), "piop_cells": len(rows)}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--pio-dir", required=True, type=Path)
    parser.add_argument("--single-json", required=True, type=Path)
    parser.add_argument("--diagnostic-json", type=Path, help="optional log_n=24 auxiliary run; never replaces primary results")
    parser.add_argument("--output", required=True, type=Path, help="Markdown path; matching .json is also saved")
    options = parser.parse_args()
    piop_path = (options.pio_dir / "pio_bitwidth.json").resolve()
    single_path = options.single_json.resolve()
    piop, single = read_json(piop_path), read_json(single_path)
    rows = piop_comparison(piop)
    result = {"schema_version": 1, "reference_source": "Tables pasted in the user request",
              "cost_ratio_definition": "local/paper; time ratios >1 mean slower locally",
              "inputs": {"piop": {"path": str(piop_path), "sha256": sha256(piop_path), "metadata": piop["metadata"]},
                         "single_instance": {"path": str(single_path), "sha256": sha256(single_path),
                                             "host": single.get("host"), "cpu_affinity": single.get("cpu_affinity"),
                                             "rss_instrumentation": single.get("rss_instrumentation")}},
              "piop": rows, "single_instance": single_comparison(single), "summary": summarize(rows),
              "memory_diagnostics": memory_diagnostics(single),
              "reference_precision": {"piop_proof_bytes": "exact integer bytes",
                                      "single_proof_kib": "rounded to 0.01 KiB; reference bytes approximately +/-5.12 B",
                                      "other_costs": "ratios use the rounded values supplied by the user"}}
    supplement = options.pio_dir / "host-supplement.json"
    if supplement.is_file():
        result["inputs"]["piop"]["host_supplement"] = {
            "path": str(supplement.resolve()), "sha256": sha256(supplement), "metadata": read_json(supplement)}
    if options.diagnostic_json:
        diagnostic_path = options.diagnostic_json.resolve()
        result["inputs"]["diagnostic"] = {"path": str(diagnostic_path), "sha256": sha256(diagnostic_path)}
        result["size_diagnostic"] = size_diagnostic(single, read_json(diagnostic_path))
    output = options.output.resolve().with_suffix(".md")
    output.parent.mkdir(parents=True, exist_ok=True)
    output.write_text(render(result), encoding="utf-8")
    output.with_suffix(".json").write_text(json.dumps(result, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    print(f"Saved {output}")
    print(f"Saved {output.with_suffix('.json')}")
    print(json.dumps(result["summary"], ensure_ascii=False, indent=2))


if __name__ == "__main__":
    try:
        main()
    except (KeyError, TypeError, ValueError, OSError) as error:
        print(f"Comparison failed: {error}", file=sys.stderr)
        sys.exit(1)

#!/usr/bin/env python3
"""End-to-end stream benchmark: real GPU encode -> simulated Wi-Fi -> real GPU decode, on this PC only.

  scripts/bench.py --clip game.y4m [--profiles near,nextroom,far,lossy,step] [--secs 20] [--runs 1]

Any clip ffmpeg can read works. Uses its own ports and key, so a running streamdeck-host is not disturbed.
"""
import argparse, os, re, statistics, subprocess, sys, time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
BIN = os.environ.get("BENCH_BIN", os.path.join(ROOT, "target", "release"))
PSK = "bench-only-key"


def phase_windows(profile, start, end):
    """Yield observed intervals in seconds from the simulator's first media packet."""
    if end <= start:
        return
    bounds = [(0.0, "warmup"), (3.0, "baseline")]
    if profile in ("step", "wan-step"):
        bounds += [(8.0, "step"), (16.0, "recovery")]
    elif profile == "scan":
        # Match netsim's away_until: three 210 ms absences, 25 ms apart,
        # every 2.5037 s starting with the first cycle past 4 s.
        cycle = 2
        while cycle * 2.5037 < end:
            for burst in range(3):
                away = cycle * 2.5037 + burst * 0.235
                bounds += [(away, "scan"), (away + 0.21, "recovery")]
            cycle += 1
    for (left, phase), right in zip(bounds, [t for t, _ in bounds[1:]] + [end]):
        left, right = max(left, start), min(right, end)
        if right > left:
            yield phase, left, right


def phase_metrics(profile, client_out, sim_out):
    media = re.search(r"^NETSIM_TIMING media_epoch_us=(\d+)$", sim_out, re.MULTILINE)
    timing = re.search(r"^BENCH_TIMING epoch_us=(\d+) duration_us=(\d+) fps=(\d+)$",
                       client_out, re.MULTILINE)
    if not media or not timing:
        return []
    client_us, duration_us, fps = map(int, timing.groups())
    offset_us = client_us - int(media[1])
    windows = list(phase_windows(profile, offset_us / 1e6, (offset_us + duration_us) / 1e6))
    phases = {}
    for phase, left, right in windows:
        row = phases.setdefault(phase, dict(phase=phase, seconds=0.0))
        row["seconds"] += right - left

    samples = {"arrival": [], "playout": []}
    for kind, at, sent in re.findall(r"^BENCH_SAMPLE (arrival|playout) (\d+) (-|-?\d+)$",
                                     client_out, re.MULTILINE):
        at_us = int(at)
        samples[kind].append(((offset_us + at_us) / 1e6, None if sent == "-" else at_us - int(sent)))
    # Use one offset for every phase and both streams so a sustained delay increase remains visible.
    best = min((delay for _, delay in samples["arrival"] if delay is not None), default=0)
    for kind, events in samples.items():
        metrics = {phase: dict(frames=0, delays=[], gaps=[], freezes=0, frozen_s=0.0) for phase in phases}
        window_index = 0
        prev = None
        for at, delay in events:
            while window_index < len(windows) and at >= windows[window_index][2]:
                window_index += 1
            if window_index < len(windows):
                phase, left, _ = windows[window_index]
                if at >= left:
                    row = metrics[phase]
                    row["frames"] += 1
                    if delay is not None:
                        row["delays"].append((delay - best) / 1000)
                    if prev is not None:
                        gap = at - prev
                        row["gaps"].append(gap * 1000)
                        row["freezes"] += gap > 0.05
            if prev is not None and at - prev > 0.05:
                # Attribute the frozen time to each phase it overlaps.
                for phase, left, right in windows:
                    metrics[phase]["frozen_s"] += max(0.0, min(at, right) - max(prev + 1 / fps, left))
            prev = at

        for phase, row in phases.items():
            m = metrics[phase]
            row[kind] = dict(fps=m["frames"] / row["seconds"], delay_p95=p95(m["delays"]),
                             gap_p95=p95(m["gaps"]), freezes=m["freezes"],
                             frozen_pct=100 * m["frozen_s"] / row["seconds"])
    return list(phases.values())


def p95(values):
    if not values:
        return "-"
    values.sort()
    return f"{values[int((len(values) - 1) * 0.95 + 0.5)]:.1f}"


def run(a, profile, seed, port):
    width, height = map(int, a.source_size.split("x"))
    src = (f"fdsrc fd=0 blocksize={width * height * 3 // 2} ! rawvideoparse format=nv12 width={width} "
           f"height={height} framerate={a.source_fps}/1 colorimetry=bt709 ! identity sync=true")
    base_log = os.environ.get("BENCH_LOG", "debug")
    host_log_level = base_log if "debug" in base_log or "trace" in base_log else f"{base_log},streamdeck_host::video=debug"
    env = dict(os.environ, RUST_LOG=base_log, STREAMDECK_BENCH_TIMING="1")
    host_env = dict(os.environ, RUST_LOG=host_log_level)
    host_log_path = os.path.join(a.out, f"{profile}-{seed}.host.log")
    feeder = host = sim = None
    host_log = open(host_log_path, "w")
    try:
        feeder = subprocess.Popen(
            ["ffmpeg", "-v", "error", "-stream_loop", "-1", "-i", a.clip, "-vf", f"scale={width}:{height}",
             "-pix_fmt", "nv12", "-f", "rawvideo", "-"],
            stdout=subprocess.PIPE, stderr=subprocess.DEVNULL)
        host = subprocess.Popen(
            [f"{BIN}/streamdeck-host", "--port", str(port), "--source", "test", "--test-source", src,
             "--psk", PSK, "--no-input", "--local-only", *a.host_arg],
            stdin=feeder.stdout, stdout=host_log, stderr=subprocess.STDOUT, env=host_env)
        feeder.stdout.close()
        time.sleep(1.2)
        sim = subprocess.Popen(
            [f"{BIN}/streamdeck-netsim", "--listen", str(port + 1), "--host-port", str(port),
             "--profile", profile, "--seed", str(seed), "--secs", str(a.secs + 1), "--bench-timing"],
            stdout=subprocess.PIPE, text=True)
        time.sleep(0.2)
        cmd = [f"{BIN}/streamdeck-client", "--host", f"127.0.0.1:{port + 1}", "--psk", PSK, "--codec", a.codec,
               "--width", a.size.split("x")[0], "--height", a.size.split("x")[1],
               "--fps", str(a.source_fps),
               "--max-bitrate", str(a.max_bitrate), "--headless-bench", str(a.secs)]
        if a.dump:
            cmd += ["--bench-dump", os.path.join(a.out, f"{profile}-{seed}.h265")]
        client = subprocess.run(cmd, capture_output=True, text=True, timeout=a.secs + 25, env=env)
        with open(os.path.join(a.out, f"{profile}-{seed}.client.log"), "w") as f:
            f.write(client.stderr)
        try:
            sim_out = sim.communicate(timeout=4)[0]
        except subprocess.TimeoutExpired:
            sim_out = ""
    finally:
        for p in (sim, host, feeder):
            if p is not None:
                p.kill()
                p.wait()
        host_log.close()
    with open(host_log_path) as f:
        log = f.read()
    out = client.stdout
    if "BENCH_FEEL" not in out:
        sys.exit(f"{profile}: client failed\n{client.stderr[-1500:]}\n{log[-1500:]}")
    rows = [row for line in sim_out.splitlines() if (row := line.split()) and row[0].isdigit()]
    # Skip the first 3 s so this reports steady state, not the ramp.
    steady = rows[3:a.secs]
    cap = statistics.mean(float(r[1][:-1]) for r in steady) if steady else 0
    got = statistics.mean(float(r[2][:-1]) for r in steady) if steady else 0
    num = lambda k: float(re.search(rf"{re.escape(k)}=(-?[\d.]+)", out).group(1))
    feel = out.split("BENCH_FEEL", 1)[1]
    delay = [float(x) for x in re.search(r"p50=([\d.]+) p95=([\d.]+) p99=([\d.]+)", feel).groups()]
    res = dict(profile=profile, seed=seed, cap=cap, got=got, use=100 * got / cap if cap else 0, fps=num("avg_fps"),
               d50=delay[0], d95=delay[1], d99=delay[2], f50=num("freezes>50ms"), f100=num(">100ms"),
               frozen=num("frozen_pct"), maxgap=num(" max"), plis=log.count("Requested immediate keyframe"),
               nacks=num("nacks"), phases=phase_metrics(profile, out, sim_out))
    if a.verbose:
        print(sim_out)
    return res


def main():
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("--clip", required=True)
    p.add_argument("--profiles", default="near,nextroom,far,lossy,step")
    p.add_argument("--secs", type=int, default=20)
    p.add_argument("--runs", type=int, default=1)
    p.add_argument("--size", default="1920x1080")
    p.add_argument("--source-size", default="1920x1080")
    p.add_argument("--source-fps", type=int, default=90)
    p.add_argument("--codec", default="hevc10")
    p.add_argument("--max-bitrate", type=int, default=65000)
    p.add_argument("--host-arg", action="append", default=[])
    p.add_argument("--dump", action="store_true", help="keep the delivered stream + per-frame CSV in --out")
    p.add_argument("--out", default="/tmp/streamdeck-bench")
    p.add_argument("--port", type=int, default=48700)
    p.add_argument("-v", "--verbose", action="store_true")
    a = p.parse_args()
    os.makedirs(a.out, exist_ok=True)
    print(f"{'profile':9} {'link':>6} {'used':>6} {'use%':>5} {'fps':>5} | {'delay p50/p95/p99 ms':>21} | "
          f"{'>50ms':>5} {'>100':>4} {'max':>5} {'frozen%':>7} | {'PLI':>3} {'NACK':>4} ", flush=True)
    phase_results = []
    port = a.port
    for profile in a.profiles.split(","):
        for seed in range(1, a.runs + 1):
            r = run(a, profile, seed, port)
            port += 2
            phase_results.extend((profile, seed, phase) for phase in r["phases"])
            print(f"{profile:9} {r['cap']:5.0f}M {r['got']:5.1f}M {r['use']:5.0f} {r['fps']:5.1f} | "
                  f"{r['d50']:6.1f} {r['d95']:6.1f} {r['d99']:7.1f} | {r['f50']:5.0f} {r['f100']:4.0f} {r['maxgap']:5.0f} "
                  f"{r['frozen']:7.2f} | {r['plis']:3d} {r['nacks']:4.0f}", flush=True)

    if phase_results:
        print("\nPhase metrics (seconds from first media packet)")
        print(f"{'profile':9} {'seed':>4} {'phase':>8} {'secs':>6} {'timing':>8} {'fps':>6} "
              f"{'delay p95 ms':>12} {'gap p95 ms':>10} {'>50ms':>5} {'frozen%':>7}")
        for profile, seed, row in phase_results:
            for kind in ("arrival", "playout"):
                m = row[kind]
                print(f"{profile:9} {seed:4d} {row['phase']:>8} {row['seconds']:6.2f} {kind:>8} "
                      f"{m['fps']:6.1f} {m['delay_p95']:>12} {m['gap_p95']:>10} "
                      f"{m['freezes']:5d} {m['frozen_pct']:7.2f}")


main()

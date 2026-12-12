#!/usr/bin/env python3
"""End-to-end stream benchmark: real GPU encode -> simulated Wi-Fi -> real GPU decode, on this PC only.

  scripts/bench.py --clip game.y4m [--profiles near,nextroom,far,lossy,step] [--secs 20] [--runs 1]

Any clip ffmpeg can read works. Uses its own ports and key, so a running deckstream-host is not disturbed.
"""
import argparse, os, re, statistics, subprocess, sys, time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
BIN = os.environ.get("BENCH_BIN", os.path.join(ROOT, "target", "release"))
PSK = "bench-only-key"


def run(a, profile, seed, port):
    width, height = map(int, a.source_size.split("x"))
    src = (f"fdsrc fd=0 blocksize={width * height * 3 // 2} ! rawvideoparse format=nv12 width={width} "
           f"height={height} framerate={a.source_fps}/1 colorimetry=bt709 ! identity sync=true")
    base_log = os.environ.get("BENCH_LOG", "debug")
    host_log_level = base_log if "debug" in base_log or "trace" in base_log else f"{base_log},deckstream_host::video=debug"
    env = dict(os.environ, RUST_LOG=base_log)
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
            [f"{BIN}/deckstream-host", "--port", str(port), "--source", "test", "--test-source", src,
             "--psk", PSK, "--no-input", "--local-only", *a.host_arg],
            stdin=feeder.stdout, stdout=host_log, stderr=subprocess.STDOUT, env=host_env)
        feeder.stdout.close()
        time.sleep(1.2)
        sim = subprocess.Popen(
            [f"{BIN}/deckstream-netsim", "--listen", str(port + 1), "--host-port", str(port),
             "--profile", profile, "--seed", str(seed), "--secs", str(a.secs + 1)],
            stdout=subprocess.PIPE, text=True)
        time.sleep(0.2)
        cmd = [f"{BIN}/deckstream-client", "--host", f"127.0.0.1:{port + 1}", "--psk", PSK, "--codec", a.codec,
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
    rows = [r.split() for r in sim_out.splitlines()[1:]]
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
               nacks=num("nacks"))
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
    p.add_argument("--out", default="/tmp/deckstream-bench")
    p.add_argument("--port", type=int, default=48700)
    p.add_argument("-v", "--verbose", action="store_true")
    a = p.parse_args()
    os.makedirs(a.out, exist_ok=True)
    print(f"{'profile':9} {'link':>6} {'used':>6} {'use%':>5} {'fps':>5} | {'delay p50/p95/p99 ms':>21} | "
          f"{'>50ms':>5} {'>100':>4} {'max':>5} {'frozen%':>7} | {'PLI':>3} {'NACK':>4} ", flush=True)
    port = a.port
    for profile in a.profiles.split(","):
        for seed in range(1, a.runs + 1):
            r = run(a, profile, seed, port)
            port += 2
            print(f"{profile:9} {r['cap']:5.0f}M {r['got']:5.1f}M {r['use']:5.0f} {r['fps']:5.1f} | "
                  f"{r['d50']:6.1f} {r['d95']:6.1f} {r['d99']:7.1f} | {r['f50']:5.0f} {r['f100']:4.0f} {r['maxgap']:5.0f} "
                  f"{r['frozen']:7.2f} | {r['plis']:3d} {r['nacks']:4.0f}", flush=True)


main()

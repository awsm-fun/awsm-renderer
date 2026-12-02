#!/bin/zsh
# trace.sh <name> [gpu-pid | profile-substring] [seconds]
#
# Records a Metal System Trace of a Chrome GPU process (real per-encoder GPU
# durations, unlike WebGPU timestamp queries on Apple GPUs) and prints the
# median and 10th-percentile time of every encoder across the frames that
# share the most common encoder sequence, skipping frames that overlap a
# clocked-down stretch of the GPU. See docs/PROFILING-METAL.md.
#
# The GPU process: a PID, or the first Chrome GPU process whose parent's
# command line contains the substring (default "puppeteer": a DevTools-MCP or
# Puppeteer-launched Chrome, so your own browser is never traced).
set -e
here=${0:A:h}
name=$1; target=${2:-puppeteer}; secs=${3:-5}
if [[ $target == <-> ]]; then
  pid=$target
else
  pids=($(for p in $(pgrep -f "type=gpu-process"); do pp=$(ps -o ppid= -p $p | tr -d ' '); ps -o args= -p $pp | grep -q -- "$target" && echo $p; done))
  if (( ${#pids} > 1 )); then
    # Another session's browser would be traced (and shares the GPU): pick one.
    echo "several Chrome GPU processes match '$target': ${pids[*]} — pass the PID"; exit 1
  fi
  pid=${pids[1]}
fi
[[ -n $pid ]] || { echo "no Chrome GPU process matching '$target'"; exit 1; }
rm -rf $name.trace
xcrun xctrace record --template 'Metal System Trace' --attach $pid --time-limit ${secs}s --output $name.trace >/dev/null 2>&1
xcrun xctrace export --input $name.trace --xpath '/trace-toc/run[@number="1"]/data/table[@schema="metal-gpu-intervals"]' > $name.xml 2>/dev/null
xcrun xctrace export --input $name.trace --xpath '/trace-toc/run[@number="1"]/data/table[@schema="gpu-performance-state-intervals"]' > ${name}_ps.xml 2>/dev/null
python3 -I -B $here/xavg.py $name.xml ${name}_ps.xml $pid

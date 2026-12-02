#!/bin/zsh
# counters.sh <name> <encoder-index:label>... [-- gpu-pid | profile-substring]
#
# Records Metal GPU Counters (occupancy, ALU / cache / texture limiters, TLB
# misses, bandwidth) for 1 s and averages each counter over the chosen
# encoders' time windows (indices as trace.sh prints them). The counter export
# is large (~2 GB per second of capture); it is streamed, then deleted.
set -e
here=${0:A:h}
name=$1; shift
encs=(); target=puppeteer
while (( $# )); do
  if [[ $1 == -- ]]; then target=$2; break; fi
  encs+=$1; shift
done
if [[ $target == <-> ]]; then pid=$target; else
  pids=($(for p in $(pgrep -f "type=gpu-process"); do pp=$(ps -o ppid= -p $p | tr -d ' '); ps -o args= -p $pp | grep -q -- "$target" && echo $p; done))
  if (( ${#pids} > 1 )); then
    # Another session's browser would be traced (and shares the GPU): pick one.
    echo "several Chrome GPU processes match '$target': ${pids[*]} — pass the PID"; exit 1
  fi
  pid=${pids[1]}
fi
rm -rf $name.trace
xcrun xctrace record --template 'Metal System Trace' --instrument 'Metal GPU Counters' --attach $pid --time-limit 1s --output $name.trace >/dev/null 2>&1
for t in metal-gpu-intervals gpu-counter-info gpu-counter-value; do
  xcrun xctrace export --input $name.trace --xpath "/trace-toc/run[@number=\"1\"]/data/table[@schema=\"$t\"]" > ${name}_$t.xml 2>/dev/null
done
python3 -I -B $here/xcount.py ${name}_metal-gpu-intervals.xml ${name}_gpu-counter-info.xml ${name}_gpu-counter-value.xml $encs
rm -f ${name}_gpu-counter-value.xml

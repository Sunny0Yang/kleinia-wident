#!/usr/bin/env bash
# A video call as far as the sound goes: a stream that plays with the
# Communication role and a stream that records, both in a scope of their
# own, for 30 seconds. The recording takes what the output plays, so that
# no microphone is needed; neither makes a sound.
#
# Prints the monotonic microseconds at which the call started and at which
# it ended, one to a line: START <us> and END <us>.
set -eu

scratch="$(mktemp -d /tmp/wident-s6-call-XXXXXX)"
trap 'rm -rf "$scratch"' EXIT
tone="$scratch/tone.wav"
python3 - "$tone" <<'PYEOF'
import math, struct, sys, wave
rate = 48000
with wave.open(sys.argv[1], "wb") as tone:
    tone.setnchannels(1)
    tone.setsampwidth(2)
    tone.setframerate(rate)
    tone.writeframes(b"".join(struct.pack("<h", int(8000 * math.sin(2 * math.pi * 440 * index / rate))) for index in range(rate * 35)))
PYEOF

now() { python3 -c 'import time; print(time.monotonic_ns() // 1000)'; }

started="$(now)"
systemd-run --user --scope --quiet --unit=wident-s6-call bash -c '
    pw-cat -p --volume 0 --media-role Communication "'"$tone"'" &
    playing=$!
    pw-cat -r --volume 0 -P "{ media.role=Communication stream.capture.sink=true }" "'"$scratch/recording.wav"'" &
    recording=$!
    sleep 30
    kill "$recording" "$playing"
    wait "$recording" "$playing" 2>/dev/null || true'
ended="$(now)"

echo "START $started"
echo "END $ended"

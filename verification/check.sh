#!/bin/sh
# Run from a disposable directory, including all TLC metadata and traces.
set -eu
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
suite=${1:-all}
case "$suite" in
    all|foundations|database|scheduler|runtime) ;;
    *) echo "usage: $0 [all|foundations|database|scheduler|runtime]" >&2; exit 2 ;;
esac
root=$(dirname "$0")
cp "$root"/foundations/*.tla "$root"/foundations/cases.sh "$root"/database/*.tla "$root"/database/database.sh "$work"
cp "$root"/runtime/*.tla "$root"/runtime/runtime.sh "$work"
cp "$root"/../tests/runtime/trace.jsonl "$work"/runtime.jsonl
cp "$root"/scheduler/*.tla "$root"/scheduler/scheduler.sh "$work"
cp "$root"/../tests/scheduler/trace.jsonl "$work"
cd "$work"

curl -fsSL -o jre.tar.gz \
    https://github.com/adoptium/temurin21-binaries/releases/download/jdk-21.0.13.1%2B2/OpenJDK21U-jre_x64_linux_hotspot_21.0.13.1_2.tar.gz
curl -fsSL -o tla2tools.jar \
    https://github.com/tlaplus/tlaplus/releases/download/v1.7.4/tla2tools.jar
sha256sum -c <<'SHA256'
18f44fab9065217f3ba61d0eef8a7b5f3c3713aa7293001b0d4ac10ede3850f0  jre.tar.gz
936a262061c914694dfd669a543be24573c45d5aa0ff20a8b96b23d01e050e88  tla2tools.jar
SHA256
mkdir jre
tar -xf jre.tar.gz -C jre --strip-components=1
jre/bin/java -version

run_tlc() {
    module=$1 spec=$2 property=$3 expected=$4 constants=${5:-}
    printf '\n%s %s %s %s (expect exit %s)\n' "$module" "$constants" "$spec" "$property" "$expected"
    cat > "$module.cfg" <<CFG
$constants
SPECIFICATION $spec
CHECK_DEADLOCK FALSE
$property
CFG
    # TLC's default directory names can collide between runs in the same second.
    states=$(mktemp -d "$work/states.XXXXXX")
    status=0
    jre/bin/java -Djava.io.tmpdir="$work" -XX:+UseParallelGC -Xmx128m -jar tla2tools.jar \
        -workers 1 -metadir "$states" -difftrace "$module.tla" > log 2>&1 || status=$?

    case "$expected" in
        0)  message="Model checking completed. No error has been found." ;;
        12) if [ "${6:-}" = initial ]; then
                message="Error: Invariant ${property#INVARIANT } is violated by the initial state:"
            else
                message="Error: Invariant ${property#INVARIANT } is violated."
            fi ;;
        13) if [ "$spec" = Check ] || [ "$spec" = Spec ] || [ "$spec" = Async ] || [ "$spec" = Combined ] || [ "$spec" = Race ]; then
                message="Error: Action property ${property#PROPERTY } is violated."
            else
                message="Error: Temporal properties were violated."
            fi ;;
    esac
    if [ "$status" != "$expected" ] || ! grep -Fxq "$message" log; then
        cat log >&2
        echo "Expected TLC exit $expected and '$message', got exit $status" >&2
        exit 1
    fi
    if [ "$status" = 0 ]; then
        grep '^[0-9].*states generated, .* distinct states found, 0 states left on queue\.' log
    else
        # Retain continuation lines of record-valued states and cycle edges.
        sed -n '/^Error:/,/^\(Finished checking\|[0-9].* states generated,\)/p' log
    fi
}

if [ "$suite" = all ] || [ "$suite" = runtime ]; then
    . ./runtime.sh
    if [ "$suite" = runtime ]; then exit 0; fi
fi

if [ "$suite" = all ] || [ "$suite" = scheduler ]; then
    . ./scheduler.sh
    if [ "$suite" = scheduler ]; then exit 0; fi
fi

if [ "$suite" = all ] || [ "$suite" = database ]; then
    . ./database.sh
    if [ "$suite" = database ]; then exit 0; fi
fi

. ./cases.sh

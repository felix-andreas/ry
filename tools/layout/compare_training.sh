#!/usr/bin/env bash
# Builds one libR per training profile from the same source, so that
# tools/bench/tooling/compare_builds.py can say which training makes the faster release. Each
# variant goes through the steps of tools/layout/optimize.sh, but the variants share the
# instrumented build, the PGO training runs, `ry` and base R, and nothing is embedded. Every step
# leaves a stamp, so a run that was stopped continues where it was.
#
#   mix       the PGO and BOLT training of the `mix` set (tools/layout/train.py)
#   both      `mix` and `packages`, weighed equally (tools/layout/weigh_profiles.py)
#   codebase  a slice of the finbench code base. This is the upper bound of what training can give.
#             It is never shipped, because the code bases are the score.
#
# usage: tools/layout/compare_training.sh prepare
#        tools/layout/compare_training.sh VARIANT...
#
# The variants need `prepare`, llvm-bolt (LLVM_BOLT, else on PATH), and the corpus libraries of
# `just bench-packages install` and `just corpus`. Everything is written under
# target/compare-training, and `prepare` ends by printing how to name a variant for
# compare_builds.py.
set -euo pipefail
cd "$(dirname "$0")/../.."
triple=x86_64-unknown-linux-gnu
work=$PWD/target/compare-training
mkdir -p "$work"
export RUSTC_WRAPPER=$PWD/tools/layout/rustc-wrapper.sh CARGO_PROFILE_RELEASE_STRIP=false
profdata=$(rustc --print sysroot)/lib/rustlib/$triple/bin/llvm-profdata
bolt=$(realpath "$(command -v "${LLVM_BOLT:-llvm-bolt}")")
merge_fdata=$(dirname "$bolt")/merge-fdata
plain=$work/plain/$triple/release
ry=$plain/ry
export RY_BASE_R=$work/base-r

# build DIRECTORY FLAGS CARGO-ARGUMENTS...: a release build in its own target directory, because
# cargo does not see the wrapper's flags.
build() {
	local directory=$1 flags=$2
	shift 2
	RY_LAYOUT_RUSTFLAGS=$flags CARGO_TARGET_DIR=$work/$directory \
		cargo build --release --locked --target $triple "$@" >> "$work/$directory.log" 2>&1 ||
		{ tail -30 "$work/$directory.log" >&2; exit 1; }
}

# once NAME COMMAND...: runs the command unless its stamp exists, which records the time it took.
once() {
	local name=$1 started=$SECONDS
	shift
	[ ! -e "$work/$name.done" ] || return 0
	echo "$(date -u +%T) $name" >&2
	"$@"
	echo "$((SECONDS - started)) s" > "$work/$name.done"
	echo "$(date -u +%T) $name took $((SECONDS - started)) s" >&2
}

# train SET RUNTIME: runs a training set on a runtime.
train() {
	if [ "$1" = codebase ]; then
		python3 -I tools/bench/tooling/compare_builds.py --suites codebases --rounds 1 \
			--codebases "$work/codebases/finbench-only" --files '[0-9][0-9]3' \
			"jit=$ry,RY_LIBR=$2" "nojit=$ry,RY_LIBR=$2,RY_JIT=off" >&2
	else
		RY_LIBR=$2 python3 -I tools/layout/train.py "$ry" --set "$1" >&2
	fi
}

profile_pgo() {
	rm -rf "${work:?}/pgo-${1:?}"
	LLVM_PROFILE_FILE=$work/pgo-$1/%4m.profraw train "$1" "$work/instrumented/$triple/release/libR.so"
	"$profdata" merge -o "$work/pgo-$1.profdata" "$work/pgo-$1"
}

codebases() {
	local domain kept
	rm -rf "${work:?}/codebases"
	mkdir -p "$work/codebases/temporary" "$work/codebases/prepared" "$work/codebases/finbench-only"
	python3 -I tools/bench/tooling/generate.py --out "$work/codebases/generated" \
		--lines 300000 --files 500 --seed 1 --ry "$ry" > /dev/null
	# The filter matches no test file: this only leaves the copies `oracle bench` prepares.
	for domain in finance datascience biostatistics; do
		TMPDIR=$work/codebases/temporary "$plain/oracle" bench --ry "$ry" --ry-only --keep \
			--filter NOMATCH "$work/codebases/generated/$domain" >&2 || true
	done
	for kept in "$work"/codebases/temporary/ry-bench-*/*bench; do
		mv "$kept" "$work/codebases/prepared/"
	done
	for kept in finbench dsbench biobench; do
		[ -d "$work/codebases/prepared/$kept" ] || { echo "error: no prepared copy of $kept" >&2; exit 1; }
	done
	ln -s ../prepared/finbench "$work/codebases/finbench-only/finbench"
}

prepare() {
	local set
	once plain-runtime build plain "" -p libr -p rcmd
	once plain-ry build plain "" -p ry-lang
	once plain-oracle build plain "" -p oracle
	once instrumented-runtime build instrumented "-Cprofile-generate=$work/pgo-default" -p libr -p rcmd
	once base-r tools/base-r/build.sh "$RY_BASE_R" "$plain/ry-rcmd" "$plain/libR.so"
	cp "$plain/libRblas.so" "$plain/libRlapack.so" "$work/instrumented/$triple/release/"
	once codebases codebases
	for set in mix packages codebase; do
		once "pgo-$set" profile_pgo "$set"
	done
	echo "variant: NAME=$ry,RY_BASE_R=$RY_BASE_R,RY_LIBR=$work/NAME/runtime/libR.so"
}

optimized_build() {
	local variant=$1 set directory inputs=()
	shift
	rm -rf "${work:?}/${variant:?}"
	rm -f "$work/$variant.log"
	for directory in runtime pgo-only instrumented; do
		mkdir -p "$work/$variant/$directory"
		cp "$plain/libRblas.so" "$plain/libRlapack.so" "$work/$variant/$directory/"
	done
	for set in "$@"; do inputs+=("$work/pgo-$set.profdata"); done
	python3 -I tools/layout/weigh_profiles.py pgo "$profdata" "$work/$variant/pgo.profdata" "${inputs[@]}"
	build "$variant" "-Cprofile-use=$work/$variant/pgo.profdata -Cllvm-args=-pgo-warn-missing-function -Clink-arg=-Wl,--emit-relocs" -p libr -p rcmd
	if grep -E 'hash mismatch|profile data may be (out of date|corrupt)|function control flow change' "$work/$variant.log" >&2; then
		echo "error: the profile does not match the code" >&2
		exit 1
	fi
	echo "$variant: $(grep -c 'no profile data available' "$work/$variant.log" || true) functions without a profile record" >&2
	cp "$work/$variant/$triple/release/libR.so" "$work/$variant/pgo-only/"
	finish "$work/$variant/pgo-only/libR.so"
}

finish() {
	objcopy --remove-relocations='*' "$1"
	strip --strip-debug "$1"
}

lay_out() {
	local variant=$1 library=$work/$1/$triple/release/libR.so raw=$work/$1/bolt-raw set started directories=()
	shift
	python3 -I tools/layout/hot_functions.py "$profdata" "$work/$variant/pgo.profdata" "$library" > "$work/$variant/hot.txt"
	rm -rf "${work:?}/${variant:?}/bolt-raw"
	mkdir -p "$raw"
	"$bolt" "$library" -o "$work/$variant/instrumented/libR.so" -instrument \
		-funcs-file-no-regex="$work/$variant/hot.txt" \
		-instrumentation-file="$raw/libR.fdata" -instrumentation-file-append-pid > "$work/$variant/bolt-instrument.log"
	grep 'Number of function descriptors' "$work/$variant/bolt-instrument.log" >&2
	for set in "$@"; do
		started=$SECONDS
		train "$set" "$work/$variant/instrumented/libR.so"
		echo "$variant: BOLT training on $set took $((SECONDS - started)) s" >&2
		mkdir -p "$raw/$set"
		find "$raw" -maxdepth 1 -name '*.fdata' -exec mv -t "$raw/$set" {} +
		directories+=("$raw/$set")
	done
	python3 -I tools/layout/weigh_profiles.py bolt "$merge_fdata" "$work/$variant/libR.fdata" "${directories[@]}"
	"$bolt" "$library" -o "$work/$variant/runtime/libR.so" -data="$work/$variant/libR.fdata" \
		-reorder-blocks=ext-tsp -reorder-functions=cdsort -split-functions -split-all-cold \
		-split-eh -icf=safe -use-gnu-stack -dyno-stats > "$work/$variant/bolt.log"
	python3 -I tools/layout/gnu_stack.py restore "$work/$variant/runtime/libR.so"
	python3 -I tools/layout/gnu_stack.py check "$work/$variant/runtime/libR.so"
	finish "$work/$variant/runtime/libR.so"
	rm -rf "${work:?}/${variant:?}/bolt-raw"
}

for step in "$@"; do
	case "$step" in
	prepare) prepare; continue ;;
	mix) sets=(mix) ;;
	both) sets=(mix packages) ;;
	codebase) sets=(codebase) ;;
	*) echo "error: no variant $step" >&2; exit 2 ;;
	esac
	once "$step-build" optimized_build "$step" "${sets[@]}"
	once "$step-layout" lay_out "$step" "${sets[@]}"
done

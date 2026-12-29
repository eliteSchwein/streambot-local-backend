#!/usr/bin/env bash
# Tests whether the AMD NPU can run the face model of the webcam blur, with several settings of AMD's runtime.
# Changes nothing in the installation: every attempt compiles into its own temporary folder.
#
# Usage: test_xdna.sh [backend binary]
set -uo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT="${HOME}/.local/share/streambot/webcam"
XDNA="${ROOT}/xdna"
MODELS="${SCRIPT_DIR}/../meta/webcam"
XRT=/opt/xilinx/xrt
ATTEMPT_TIMEOUT=90

find_backend() {
  local candidate
  # The most recently built one of a checkout, then the installed one.
  # shellcheck disable=SC2012
  candidate="$(ls -t "${SCRIPT_DIR}"/../target/{debug,release}/streambot-local-backend 2>/dev/null | head -n 1)"
  [[ -n "${candidate}" ]] || candidate="$(command -v streambot-local-backend)"
  echo "${candidate}"
}

BACKEND="${1:-$(find_backend)}"
if [[ ! -x "${BACKEND}" ]]; then
  echo "No backend binary found. Run 'cargo build' first." >&2
  exit 1
fi
# Older binaries do not know the test mode and would start the backend instead.
if ! grep -q -- '--webcam-xdna-test' "${BACKEND}"; then
  echo "${BACKEND} is too old for this test. Run 'cargo build' first." >&2
  exit 1
fi
if [[ ! -d "${XDNA}/python/onnxruntime" ]]; then
  echo "AMD's NPU runtime is not installed. Install it from the admin panel first." >&2
  exit 1
fi

OUT="$(mktemp -d "${TMPDIR:-/tmp}/streambot-xdna-test.XXXXXX")"
REPORT="${OUT}/report.txt"
report() { echo "$*" | tee -a "${REPORT}"; }
# Runs a command for the report, without failing when the tool is missing.
inspect() { timeout 60 "$@" 2>&1 | head -n 60 >> "${REPORT}"; }

generation=xdna1
device="$(cat /sys/class/accel/accel*/device/device 2>/dev/null | head -n 1)"
[[ "${device}" == 0x1502 ]] || generation=xdna2

report "== System"
report "NPU ${device:-not found} (${generation}), kernel $(uname -r), locked memory $(ulimit -Hl)"
inspect ls -l /dev/accel
smi="$(command -v xrt-smi || echo "${XRT}/bin/xrt-smi")"
if [[ -x "${smi}" ]]; then
  inspect "${smi}" examine
  # AMD's own hardware test, independent of ONNX Runtime.
  echo "Running AMD's hardware test..."
  inspect "${smi}" validate
  grep -iE 'Test [0-9]+|PASS|FAIL|Validation' "${REPORT}" | head -n 20
else
  report "xrt-smi not found"
fi

library="${ROOT}/lib:${XRT}/lib:${XDNA}/python/onnxruntime/capi:${XDNA}/python/voe/lib"
best=""

# attempt <name> <generation> <model> [ENVIRONMENT=value ...] [-- option=value ...]
attempt() {
  local name="$1" kind="$2" model="$3" folder log result
  shift 3
  local -a variables=()
  while (($#)) && [[ "$1" != -- ]]; do variables+=("$1"); shift; done
  (($#)) && shift
  folder="${OUT}/${name}"
  log="${folder}/log.txt"
  mkdir -p "${folder}/cache"
  report ""
  report "== ${name}: ${kind} ${model} ${variables[*]} $*"
  env "LD_LIBRARY_PATH=${library}${LD_LIBRARY_PATH:+:${LD_LIBRARY_PATH}}" "XILINX_XRT=${XILINX_XRT:-${XRT}}" \
    XLNX_ONNX_EP_REPORT_FILE=vitisai_ep_report.json XLNX_ONNX_EP_DPU_REPORT_FILE=dpu_report.json \
    XLNX_ONNX_EP_VERBOSE=1 DEBUG_VITIS_AI_EP=1 DEBUG_LEVEL1_DPU=1 DEBUG_COMPILE_MODEL=1 "${variables[@]}" \
    timeout -k 5 "${ATTEMPT_TIMEOUT}" "${BACKEND}" --webcam-xdna-test "${kind}" "${MODELS}/${model}" "${folder}/cache" "$@" \
    > "${log}" 2>&1
  local code=$?
  result="$(grep '^RESULT' "${log}")"
  report "exit code ${code}, ${result:-no result}"
  # The model has 53 convolutions; those the NPU takes disappear from the count.
  if [[ "${result}" =~ ^RESULT\ ([0-9]+) ]] && ((BASH_REMATCH[1] < 27)) && [[ "${result}" != *"reports 0 NPU"* ]]; then
    best="${best:+${best}, }${name}"
  fi
  {
    grep -iE 'error|fail|unsupport|not support|fallback|fall back|fingerprint|xclbin|overlay|subgraph|exception|NPU' "${log}" \
      | grep -vE '^RESULT|It will be overwritten|Getting runtime path' | cut -c1-300 | sort -u | head -n 40
    [[ -n "${result}" ]] || tail -n 10 "${log}" | cut -c1-300
    echo "files: $(cd "${folder}/cache" && find . -type f -printf '%f(%s) ' | head -c 1500)"
  } >> "${REPORT}"
}

xint8=face_yunet_xdna_xint8.onnx
a16w8=face_yunet_xdna.onnx
if [[ "${generation}" == xdna1 ]]; then
  # AMD's X1 mode switches these on, but its preset is made for the hardware file of XDNA2.
  plain=(enable_txn_elf=0 is_preemptible=0 dd_use_elf_flow=0 enable_preemption=0)
  attempt backend xdna1 "${xint8}"
  attempt plain xdna1 "${xint8}" -- "${plain[@]}"
  attempt plain-a16w8 xdna1 "${a16w8}" -- "${plain[@]}"
  attempt old-qdq xdna1 "${xint8}" -- target=X1-Benchmark
  attempt vision xdna1 "${xint8}" -- target=RyzenAI_vision_config_2 "${plain[@]}"
  attempt overlay xdna1 "${xint8}" XLNX_TARGET_NAME=AMD_AIE2_4x4_Overlay -- "${plain[@]}"
else
  attempt backend xdna2 "${a16w8}"
  attempt x1 xdna2 "${xint8}" -- target=X1
fi

report ""
report "== NPU used by: ${best:-none of the attempts}"
echo
echo "Report: ${REPORT}"
echo "Full logs: ${OUT}"

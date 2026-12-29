#!/usr/bin/env bash
# Installs the webcam privacy blur (face + license plate) for Streambot:
#  - native ONNX Runtime libraries delivered through the vendor wheels
#  - the detection models
#  - Coral Edge TPU runtime when a Coral is connected
#  - Rockchip NPU runtime for an existing or supplied compiled face model
#  - AMD NPU (XDNA) runtime, only with WEBCAM_XDNA_ACCEPT_EULA=yes
#
# Progress lines start with "Step:" so the backend can show them.
# Exit codes: 0 = installed, 1 = failed, 2 = system packages missing and
#             cannot be installed without a password.
set -euo pipefail

DATA_DIR="${WEBCAM_BLUR_ROOT:-${HOME}/.local/share/streambot/webcam}"
VENV="${DATA_DIR}/venv"
MODELS="${DATA_DIR}/models"
LIB_DIR="${DATA_DIR}/lib"
SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"

FACE_MODEL_URL="https://huggingface.co/opencv/face_detection_yunet/resolve/main/face_detection_yunet_2023mar.onnx"
# 640 px input: the 384 px variant misses most plates at webcam distances.
PLATE_MODEL_URL="https://github.com/ankandrew/open-image-models/releases/download/assets/yolo-v9-t-640-license-plates-end2end.onnx"
CORAL_FACE_MODEL_URL="https://github.com/google-coral/test_data/raw/master/ssd_mobilenet_v2_face_quant_postprocess_edgetpu.tflite"
LIBEDGETPU_RELEASE_API="https://api.github.com/repos/feranick/libedgetpu/releases/latest"
# AMD's Ryzen AI runtime. Only its shared libraries are used, so the Python version does not matter.
XDNA_VERSION="1.9.0"
XDNA_WHEELS_URL="https://pypi.amd.com/acas/ryzenai/${XDNA_VERSION}/linux/simple"
XDNA_ORT_WHEEL="onnxruntime-vitisai/onnxruntime_vitisai-1.30.0-py3-none-linux_x86_64.whl"
XDNA_ORT_SHA256="e70d555e840d22cd1ccbc212a7d7aeffb7a8ac12d44a4d853b8699ab58e975d1"
XDNA_ORT_SIZE=274275685
XDNA_VOE_WHEEL="voe/voe-1.9.0-py3-none-linux_x86_64.whl"
XDNA_VOE_SHA256="916738e70d8c31eed2846f69432b7628261d6c1ddf125bedc05b5e941eb9cae7"
XDNA_VOE_SIZE=2801068646
XDNA_ARCHIVE_URL="https://download.amd.com/opendownload/RyzenAI/${XDNA_VERSION}/ryzen_ai-${XDNA_VERSION}.tgz"
# The Phoenix binary is only in this 13 GB archive, about 1.49 GB from its start.
XDNA_ARCHIVE_PART=1500000000
XDNA_PHOENIX_SHA256="d3b5e845b05f91beb90555b6f50ca542e05f69379f3fd9ab15246ad344c469fe"
XDNA_LICENSE_URL="https://ryzenai.docs.amd.com/en/latest/licenses.html"
LIBRKNNRT_URL="https://github.com/airockchip/rknn-toolkit2/raw/master/rknpu2/runtime/Linux/librknn_api/aarch64/librknnrt.so"

mkdir -p "${DATA_DIR}" "${MODELS}" "${LIB_DIR}"

is_debian() {
    command -v dpkg >/dev/null 2>&1 && command -v apt-get >/dev/null 2>&1
}

apt_install() {
    if is_debian && sudo -n true 2>/dev/null; then
        sudo -n apt-get update
        sudo -n env DEBIAN_FRONTEND=noninteractive apt-get install -y "$@"
    else
        echo "Cannot install packages without a password. Run once:" >&2
        echo "  sudo apt-get install -y $*" >&2
        exit 2
    fi
}

# Installs system packages with the distro's package manager. Arguments are
# Debian package names; other distros get them mapped.
system_install() {
    if is_debian; then
        apt_install "$@"
        return
    fi

    local packages=() package
    for package in "$@"; do
        case "${package}" in
            python3-venv) ;;  # part of the python package outside Debian
            *) packages+=("${package}") ;;
        esac
    done
    (( ${#packages[@]} == 0 )) && return

    if command -v pacman >/dev/null 2>&1; then
        if sudo -n true 2>/dev/null; then
            sudo -n pacman -S --needed --noconfirm "${packages[@]}"
        else
            echo "Cannot install packages without a password. Run once:" >&2
            echo "  sudo pacman -S --needed ${packages[*]}" >&2
            exit 2
        fi
    else
        echo "Install these packages with your package manager: ${packages[*]}" >&2
        exit 2
    fi
}

# Debian architecture name of this machine (amd64, arm64, armhf).
debian_arch() {
    case "$(uname -m)" in
        x86_64) echo amd64 ;;
        aarch64|arm64) echo arm64 ;;
        armv7l|armv6l) echo armhf ;;
        *) uname -m ;;
    esac
}

download() {
    local url="$1" target="$2"
    if [[ -s "${target}" ]]; then
        return
    fi
    curl --fail --location --retry 3 --silent --show-error --output "${target}.part" "${url}"
    mv "${target}.part" "${target}"
}

has_coral() {
    # USB accelerator (before/after firmware load) or PCIe/M.2 (apex driver).
    [[ -e /dev/apex_0 ]] && return 0
    local device
    for device in /sys/bus/usb/devices/*; do
        [[ -f "${device}/idVendor" ]] || continue
        case "$(cat "${device}/idVendor"):$(cat "${device}/idProduct")" in
            1a6e:089a|18d1:9302) return 0 ;;
        esac
    done
    return 1
}

rockchip_platform() {
    local compatible
    # Device tree only exists on ARM boards.
    [[ -r /proc/device-tree/compatible ]] || return 0
    compatible="$(tr '\0' ' ' < /proc/device-tree/compatible || true)"
    for platform in rk3588 rk3576 rk3568 rk3566 rk3562; do
        if [[ "${compatible}" == *"rockchip,${platform}"* ]]; then
            # rk3566 uses the rk3568 NPU target.
            [[ "${platform}" == "rk3566" ]] && platform="rk3568"
            echo "${platform}"
            return
        fi
    done
}

# --- system packages ----------------------------------------------------------

echo "Step: system packages"
missing=()
command -v ffmpeg >/dev/null 2>&1 || missing+=(ffmpeg)
command -v v4l2-ctl >/dev/null 2>&1 || missing+=(v4l-utils)
python3 -c "import venv, ensurepip" >/dev/null 2>&1 || missing+=(python3-venv)
if (( ${#missing[@]} > 0 )); then
    system_install "${missing[@]}"
fi

# --- native library distribution ----------------------------------------------

echo "Step: inference library environment"
if [[ ! -x "${VENV}/bin/python" ]]; then
    python3 -m venv "${VENV}"
fi
"${VENV}/bin/pip" install --quiet --upgrade pip
# The wheels supply shared libraries. Inference is run by the native backend.

# --- GPU runtime ----------------------------------------------------------------

GPU_RUNTIME_FILE="${DATA_DIR}/gpu-runtime"

kernel_gpu_drivers() {
    local node
    for node in /sys/class/drm/renderD*; do
        [[ -e "${node}/device/driver" ]] && basename "$(readlink -f "${node}/device/driver")"
    done | sort -u
}

ort_has_provider() {
    "${VENV}/bin/python" - "$1" <<'EOF'
import sys
import onnxruntime as ort
if hasattr(ort, "preload_dlls"):
    try:
        ort.preload_dlls()
    except Exception:
        pass
sys.exit(0 if sys.argv[1] in ort.get_available_providers() else 1)
EOF
}

# Installs one onnxruntime variant, replacing any other.
install_ort() {
    "${VENV}/bin/pip" uninstall --quiet -y onnxruntime onnxruntime-gpu onnxruntime-openvino onnxruntime-rocm >/dev/null 2>&1 || true
    "${VENV}/bin/pip" install --quiet "$@"
}

# Detection models run on the GPU when the matching onnxruntime works here:
# NVIDIA (CUDA libraries come as pip wheels, ~2.5 GB), Intel (OpenVINO) and
# AMD (ROCm, only with a system ROCm install). Otherwise the CPU build.
setup_gpu_runtime() {
    local drivers machine current
    drivers="$(kernel_gpu_drivers)"
    machine="$(uname -m)"

    # Re-runs (updates) keep a working runtime instead of downloading it again.
    current="$(cat "${GPU_RUNTIME_FILE}" 2>/dev/null || true)"
    case "${current}" in
        cuda) ort_has_provider CUDAExecutionProvider && return 0 ;;
        openvino) ort_has_provider OpenVINOExecutionProvider && return 0 ;;
        rocm) ort_has_provider ROCMExecutionProvider && return 0 ;;
    esac

    if [[ -e /proc/driver/nvidia/version && ( "${machine}" == "x86_64" || "${machine}" == "aarch64" ) ]]; then
        echo "Installing CUDA runtime for the NVIDIA GPU..."
        if install_ort "onnxruntime-gpu[cuda,cudnn]" && ort_has_provider CUDAExecutionProvider; then
            echo cuda > "${GPU_RUNTIME_FILE}"
            return 0
        fi
        echo "CUDA runtime not usable." >&2
    fi

    if grep -qxE 'i915|xe' <<<"${drivers}" && [[ "${machine}" == "x86_64" ]]; then
        echo "Installing OpenVINO runtime for the Intel GPU..."
        # OpenCL/Level Zero compute runtime for the GPU (optional, non-fatal).
        if is_debian; then
            (apt_install intel-opencl-icd) || true
        elif command -v pacman >/dev/null 2>&1; then
            (system_install intel-compute-runtime) || true
        fi
        if install_ort onnxruntime-openvino && ort_has_provider OpenVINOExecutionProvider; then
            echo openvino > "${GPU_RUNTIME_FILE}"
            return 0
        fi
        echo "OpenVINO runtime not usable (no wheel for this Python?)." >&2
    fi

    if grep -qx amdgpu <<<"${drivers}" && [[ -d /opt/rocm && "${machine}" == "x86_64" ]]; then
        echo "Installing ROCm runtime for the AMD GPU..."
        if install_ort onnxruntime-rocm && ort_has_provider ROCMExecutionProvider; then
            echo rocm > "${GPU_RUNTIME_FILE}"
            return 0
        fi
        echo "ROCm runtime not usable." >&2
    fi

    return 1
}

echo "Step: gpu runtime"
if ! (set -euo pipefail; setup_gpu_runtime); then
    rm -f "${GPU_RUNTIME_FILE}"
    install_ort onnxruntime
    echo "No usable GPU runtime, detection runs on the CPU (or Coral/NPU)."
fi

# --- models -------------------------------------------------------------------

echo "Step: models"
download "${FACE_MODEL_URL}" "${MODELS}/face_yunet.onnx"
download "${PLATE_MODEL_URL}" "${MODELS}/plate_640.onnx"
# Superseded by plate_640.onnx.
rm -f "${MODELS}/plate.onnx"

# --- Coral Edge TPU -------------------------------------------------------------

libedgetpu_deb_url() {
    local codename="$1"
    curl -fsSL "${LIBEDGETPU_RELEASE_API}" | "${VENV}/bin/python" -c "
import json, sys
for asset in json.load(sys.stdin)['assets']:
    name = asset['name']
    if name.startswith('libedgetpu1-std_') and name.endswith('.${codename}_$(debian_arch).deb'):
        print(asset['browser_download_url'])
        break
"
}

has_libedgetpu() {
    ldconfig -p 2>/dev/null | grep -q 'libedgetpu\.so\.1' || [[ -e "${LIB_DIR}/libedgetpu.so.1" ]]
}

# The Coral needs a udev rule so the (non-root) bot user can open it. The
# Debian package ships one for the "plugdev" group; elsewhere the group of
# the current user is granted access.
# The Coral needs a udev rule so the (non-root) bot user can open it
# (install_coral_udev.sh; install.sh runs it on new systems).
ensure_coral_udev_rule() {
    if [[ -e /etc/udev/rules.d/60-streambot-edgetpu.rules ]]; then
        return
    fi
    if compgen -G "/etc/udev/rules.d/*edgetpu*" >/dev/null || compgen -G "/usr/lib/udev/rules.d/*edgetpu*" >/dev/null \
        || compgen -G "/lib/udev/rules.d/*edgetpu*" >/dev/null; then
        # Rule from the libedgetpu Debian package (group plugdev).
        if ! id -nG | tr ' ' '\n' | grep -qx plugdev; then
            echo "Add the bot user to the plugdev group to use the Coral: sudo usermod -aG plugdev $(id -un)" >&2
        fi
        return
    fi

    if sudo -n true 2>/dev/null; then
        sudo -n bash "${SCRIPT_DIR}/install_coral_udev.sh" "$(id -un)"
        echo "Replug the Coral if it is not detected."
    else
        echo "The Coral needs a udev rule for access. Run once, then replug the Coral:" >&2
        echo "  sudo bash ${SCRIPT_DIR}/install_coral_udev.sh $(id -un)" >&2
    fi
}

setup_coral() {
    download "${CORAL_FACE_MODEL_URL}" "${MODELS}/face_coral_edgetpu.tflite"

    if ! has_libedgetpu; then
        # Google's Coral apt repository is gone; feranick maintains builds of
        # libedgetpu for current Debian/Ubuntu releases.
        if is_debian; then
            local codename deb_url
            codename="$(. /etc/os-release && echo "${VERSION_CODENAME:-}")"
            if [[ "$(. /etc/os-release && echo "${ID:-}")" == "ubuntu" ]]; then
                codename="ubuntu$(. /etc/os-release && echo "${VERSION_ID:-}")"
            fi
            deb_url="$(libedgetpu_deb_url "${codename}")"
            if [[ -z "${deb_url}" ]]; then
                echo "No libedgetpu build for ${codename}/$(debian_arch)." >&2
                return 1
            fi
            download "${deb_url}" "${DATA_DIR}/libedgetpu1-std.deb"
            apt_install "${DATA_DIR}/libedgetpu1-std.deb"
        else
            # Other distros: unpack the library from the newest Debian build
            # into the private lib dir (on the worker's LD_LIBRARY_PATH).
            local deb_url extract
            deb_url="$(libedgetpu_deb_url trixie)"
            [[ -n "${deb_url}" ]] || deb_url="$(libedgetpu_deb_url bookworm)"
            if [[ -z "${deb_url}" ]]; then
                echo "No libedgetpu build for $(debian_arch)." >&2
                return 1
            fi
            download "${deb_url}" "${DATA_DIR}/libedgetpu1-std.deb"
            extract="$(mktemp -d)"
            if command -v bsdtar >/dev/null 2>&1; then
                bsdtar -xf "${DATA_DIR}/libedgetpu1-std.deb" -C "${extract}" 'data.tar.*'
            else
                (cd "${extract}" && ar x "${DATA_DIR}/libedgetpu1-std.deb")
            fi
            tar -xf "${extract}"/data.tar.* -C "${extract}"
            find "${extract}" -name 'libedgetpu.so.1*' -exec cp -P {} "${LIB_DIR}/" \;
            rm -rf "${extract}"
            [[ -e "${LIB_DIR}/libedgetpu.so.1" ]] || { echo "libedgetpu.so.1 not found in the package." >&2; return 1; }
        fi
    fi

    ensure_coral_udev_rule

    if [[ -n "${TFLITE_C_LIBRARY:-}" ]]; then
        local native_tflite
        native_tflite="$(realpath "${TFLITE_C_LIBRARY}")" || return 1
        if [[ "${native_tflite}" != "${LIB_DIR}/libtensorflowlite_c.so" ]]; then
            install -m 0644 "${native_tflite}" "${LIB_DIR}/libtensorflowlite_c.so" || return 1
        fi
    elif [[ ! -s "${LIB_DIR}/libtensorflowlite_c.so" ]] && ! ldconfig -p 2>/dev/null | grep -q 'libtensorflowlite_c\.so'; then
        echo "Coral needs the native TensorFlow Lite C library. Set TFLITE_C_LIBRARY to its path." >&2
        return 1
    fi
    download "https://raw.githubusercontent.com/opencv/opencv/4.x/data/haarcascades/haarcascade_profileface.xml" \
        "${MODELS}/haarcascade_profileface.xml" || true
}

if has_coral; then
    echo "Step: coral runtime"
    # Optional: without it faces are detected on the CPU.
    if ! (set -euo pipefail; setup_coral); then
        echo "Coral setup failed, faces are detected on the CPU." >&2
    fi
fi

# --- Rockchip NPU ---------------------------------------------------------------

setup_rknn() {
    if [[ ! -s "${MODELS}/face_yunet.rknn" ]]; then
        if [[ -z "${WEBCAM_RKNN_MODEL:-}" || ! -s "${WEBCAM_RKNN_MODEL}" ]]; then
            echo "No compiled YuNet RKNN model for ${PLATFORM}; supply it with WEBCAM_RKNN_MODEL. Faces use the CPU until it is available." >&2
            return 1
        fi
        install -m 0644 "${WEBCAM_RKNN_MODEL}" "${MODELS}/face_yunet.rknn" || return 1
    fi
    if ! ldconfig -p 2>/dev/null | grep -q 'librknnrt\.so'; then
        download "${LIBRKNNRT_URL}" "${LIB_DIR}/librknnrt.so"
    fi
}

PLATFORM="$(rockchip_platform)"
if [[ -n "${PLATFORM}" && "$(uname -m)" == "aarch64" ]] && [[ -e /dev/rknpu || -d /sys/module/rknpu ]]; then
    echo "Step: rockchip npu runtime"
    # Optional: without it faces are detected on the CPU.
    if ! (set -euo pipefail; setup_rknn); then
        echo "Rockchip NPU setup failed, faces are detected on the CPU." >&2
    fi
fi

# --- AMD NPU (XDNA) --------------------------------------------------------------

XDNA_DIR="${DATA_DIR}/xdna"
XDNA_RUNTIME_FILE="${DATA_DIR}/xdna-runtime"
# The admin panel shows this text.
XDNA_ERROR_FILE="${DATA_DIR}/xdna-error"

# 1 = Phoenix/Hawk Point, 2 = Strix, Strix Halo, Krackan and newer.
xdna_generation() {
    local device
    for device in /sys/class/accel/accel*/device; do
        [[ -r "${device}/vendor" && -r "${device}/device" ]] || continue
        case "$(cat "${device}/vendor"):$(cat "${device}/device")" in
            0x1022:0x1502) echo 1; return ;;
            0x1022:0x17f0) echo 2; return ;;
        esac
    done
}

# Not `grep -q`: it ends early, and with pipefail the broken pipe would count as "not found".
has_system_library() {
    ldconfig -p 2>/dev/null | grep -F "$1" >/dev/null
}

has_xrt_driver() {
    has_system_library libxrt_driver_xdna.so || compgen -G "/opt/xilinx/xrt/lib/libxrt_driver_xdna.so*" >/dev/null
}

# Bytes of the finished and of all NPU downloads.
XDNA_DONE=0
XDNA_TOTAL=0

# Downloads with `Progress: <bytes> <all bytes>` lines, which the backend shows as a progress bar.
# Further arguments go to curl.
download_xdna() {
    local url="$1" target="$2" size="$3" pid current
    shift 3
    curl --fail --location --retry 3 --silent --show-error --output "${target}" "$@" "${url}" &
    pid=$!
    while kill -0 "${pid}" 2>/dev/null; do
        current="$(stat -c %s "${target}" 2>/dev/null || echo 0)"
        echo "Progress: $((XDNA_DONE + current)) ${XDNA_TOTAL}"
        sleep 1
    done
    wait "${pid}" || return 1
    XDNA_DONE=$((XDNA_DONE + size))
    echo "Progress: ${XDNA_DONE} ${XDNA_TOTAL}"
}

verify_xdna() {
    if ! sha256sum --check --status <<<"$1  $2"; then
        echo "The download of $(basename "$2") is damaged, try again." >&2
        return 1
    fi
}

# Unpacks the runtime from the two wheels in $1.
unpack_xdna_runtime() {
    local downloads="$1"
    rm -rf "${XDNA_DIR}/python" "${XDNA_DIR}/cache"
    # /tmp is often too small for the wheels.
    TMPDIR="${downloads}" "${VENV}/bin/pip" install --quiet --no-deps --no-cache-dir --target "${XDNA_DIR}/python" \
        "${downloads}/${XDNA_ORT_WHEEL##*/}" "${downloads}/${XDNA_VOE_WHEEL##*/}" || return 1
    # The system's XRT matches its driver plugin, the bundled copy may not.
    rm -f "${XDNA_DIR}"/python/voe/lib/libxrt_coreutil.so*
    # Arch and others only have the wide character build, which covers what AMD's library uses.
    if ! has_system_library libncurses.so.6 && has_system_library libncursesw.so.6; then
        ln -s "$(ldconfig -p | awk '$1 == "libncursesw.so.6" && !path { path = $NF } END { print path }')" \
            "${XDNA_DIR}/python/voe/lib/libncurses.so.6" || return 1
    fi
    echo "${XDNA_VERSION}" > "${XDNA_DIR}/unpacked"
}

unpack_phoenix_xclbin() {
    local archive="$1" part="${XDNA_DIR}/phoenix-4x4.xclbin.part"
    # The archive is cut off, so tar may complain: only the checksum counts.
    (
        set +o pipefail
        tar --occurrence=1 -xzO -f "${archive}" "./voe-4.0-linux_x86_64.tar.gz" 2>/dev/null \
            | tar -xzO -f - voe-4.0-linux_x86_64/xclbins/phoenix/4x4.xclbin > "${part}"
    ) || true
    verify_xdna "${XDNA_PHOENIX_SHA256}" "${part}" || return 1
    mv "${part}" "${XDNA_DIR}/phoenix-4x4.xclbin"
}

setup_xdna() {
    local generation="$1" downloads="${XDNA_DIR}/download" runtime="" phoenix="" free_gb
    if ! has_xrt_driver; then
        if command -v pacman >/dev/null 2>&1; then
            system_install xrt xrt-plugin-amdxdna || return 1
        else
            echo "The AMD NPU needs XRT with the amdxdna plugin: https://ryzenai.docs.amd.com/en/latest/linux.html" >&2
            return 1
        fi
    fi

    if [[ "$(cat "${XDNA_DIR}/unpacked" 2>/dev/null || true)" != "${XDNA_VERSION}" ]]; then
        runtime=yes
        XDNA_TOTAL=$((XDNA_TOTAL + XDNA_ORT_SIZE + XDNA_VOE_SIZE))
    fi
    if [[ "${generation}" == "1" && ! -s "${XDNA_DIR}/phoenix-4x4.xclbin" ]]; then
        phoenix=yes
        XDNA_TOTAL=$((XDNA_TOTAL + XDNA_ARCHIVE_PART))
    fi

    if [[ -n "${runtime}${phoenix}" ]]; then
        free_gb="$(df --output=avail -BG "${DATA_DIR}" | tail -n 1 | tr -dc '0-9')"
        if (( free_gb < 15 )); then
            echo "The AMD NPU runtime needs 15 GB of free space for the installation, ${free_gb} GB are left." >&2
            return 1
        fi
        rm -rf "${downloads}"
        mkdir -p "${downloads}"
        echo "Step: downloading amd npu runtime"
    fi
    if [[ -n "${runtime}" ]]; then
        download_xdna "${XDNA_WHEELS_URL}/${XDNA_ORT_WHEEL}" "${downloads}/${XDNA_ORT_WHEEL##*/}" "${XDNA_ORT_SIZE}" || return 1
        download_xdna "${XDNA_WHEELS_URL}/${XDNA_VOE_WHEEL}" "${downloads}/${XDNA_VOE_WHEEL##*/}" "${XDNA_VOE_SIZE}" || return 1
    fi
    if [[ -n "${phoenix}" ]]; then
        download_xdna "${XDNA_ARCHIVE_URL}" "${downloads}/ryzen_ai.tgz" "${XDNA_ARCHIVE_PART}" --range "0-$((XDNA_ARCHIVE_PART - 1))" || return 1
    fi
    if [[ -n "${runtime}${phoenix}" ]]; then
        echo "Step: unpacking amd npu runtime"
    fi
    if [[ -n "${runtime}" ]]; then
        verify_xdna "${XDNA_ORT_SHA256}" "${downloads}/${XDNA_ORT_WHEEL##*/}" || return 1
        verify_xdna "${XDNA_VOE_SHA256}" "${downloads}/${XDNA_VOE_WHEEL##*/}" || return 1
        unpack_xdna_runtime "${downloads}" || return 1
    fi
    if [[ -n "${phoenix}" ]]; then
        unpack_phoenix_xclbin "${downloads}/ryzen_ai.tgz" || return 1
    fi
    rm -rf "${downloads}"

    install -m 0644 "${SCRIPT_DIR}/../meta/webcam/face_yunet_xdna.onnx" "${SCRIPT_DIR}/../meta/webcam/plate_640_xdna.onnx" "${MODELS}/" || return 1
    echo "${XDNA_VERSION}" > "${XDNA_RUNTIME_FILE}"
}

XDNA_GENERATION="$(xdna_generation)"
if [[ -n "${XDNA_GENERATION}" && "$(uname -m)" == "x86_64" ]]; then
    # An installed runtime is kept up to date: its license was accepted before.
    if [[ "${WEBCAM_XDNA_ACCEPT_EULA:-}" == "yes" || -s "${XDNA_RUNTIME_FILE}" ]]; then
        echo "Step: amd npu runtime"
        # Optional: without it the detection runs on the GPU or the CPU.
        xdna_status=0
        (set -euo pipefail; setup_xdna "${XDNA_GENERATION}") 2> "${XDNA_ERROR_FILE}.log" || xdna_status=$?
        cat "${XDNA_ERROR_FILE}.log" >&2
        rm -f "${XDNA_ERROR_FILE}"
        if (( xdna_status != 0 )); then
            rm -f "${XDNA_RUNTIME_FILE}"
            rm -rf "${XDNA_DIR}/download"
            tail -n 4 "${XDNA_ERROR_FILE}.log" > "${XDNA_ERROR_FILE}"
            [[ -s "${XDNA_ERROR_FILE}" ]] || echo "unknown error" > "${XDNA_ERROR_FILE}"
            echo "AMD NPU setup failed, it is not used for the detection." >&2
        fi
        rm -f "${XDNA_ERROR_FILE}.log"
    else
        echo "AMD NPU (XDNA${XDNA_GENERATION}) found. To use it, read AMD's license (${XDNA_LICENSE_URL}) and run this script with WEBCAM_XDNA_ACCEPT_EULA=yes."
    fi
fi

date -u +%Y-%m-%dT%H:%M:%SZ > "${DATA_DIR}/.installed"
echo "Webcam blur installed in ${DATA_DIR}"

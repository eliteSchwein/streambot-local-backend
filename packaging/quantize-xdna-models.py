#!/usr/bin/env python3
"""Creates meta/webcam/*_xdna.onnx: the blur models with 16-bit activations and 8-bit weights for AMD NPUs.

Needs Python 3.12 with amd-quark, torch (CPU), onnx, onnxruntime and opencv-python-headless.
Usage: quantize-xdna-models.py face|plate <fp32 model> <folder with calibration JPEGs> <output> [XINT8|XINT8_ADAQUANT]

The committed models were calibrated with 24 COCO val2017 images each (people, vehicles). Plates need A16W8:
A8W8 finds only a third of the plates of the original model, XINT8 about 80 %. The face model for XDNA1 is
XINT8_ADAQUANT (finetuned after the quantization, takes minutes): 98 % of the faces instead of 93 % with XINT8.
"""
import sys
from pathlib import Path

import cv2
import numpy as np
import onnx
from onnxruntime.quantization.calibrate import CalibrationDataReader
from quark.onnx import ModelQuantizer
from quark.onnx.quantization.config import Config
from quark.onnx.quantization.config.custom_config import get_default_config

SIZE = 640
IMAGES = 24
# Box decoding and NMS follow this node; they stay in FP32 on the CPU.
PLATE_POSTPROCESSING = "/model/model.22/Concat_3"


def preprocess(path: Path, plate: bool) -> np.ndarray:
    """Same input as `resized_tile` and `tensor` in src/webcam/blur/detectors.rs."""
    image = cv2.imread(str(path))
    height, width = image.shape[:2]
    ratio = SIZE / max(height, width)
    scale = round if plate else int
    size = (scale(width * ratio), scale(height * ratio))
    image = cv2.resize(image, size, interpolation=cv2.INTER_LINEAR if plate else cv2.INTER_AREA)
    canvas = np.full((SIZE, SIZE, 3), 114 if plate else 0, np.uint8)
    top, left = ((SIZE - size[1]) // 2, (SIZE - size[0]) // 2) if plate else (0, 0)
    canvas[top:top + size[1], left:left + size[0]] = image
    if plate:
        return (canvas[:, :, ::-1].transpose(2, 0, 1)[None] / 255).astype(np.float32)
    return canvas.transpose(2, 0, 1)[None].astype(np.float32)


class Images(CalibrationDataReader):
    def __init__(self, folder: Path, name: str, plate: bool) -> None:
        self.files = iter(sorted(folder.glob("*.jpg"))[:IMAGES])
        self.name, self.plate = name, plate

    def get_next(self) -> dict | None:
        path = next(self.files, None)
        return None if path is None else {self.name: preprocess(path, self.plate)}


def main() -> None:
    if len(sys.argv) not in (5, 6) or sys.argv[1] not in ("face", "plate"):
        sys.exit(__doc__)
    kind, source, folder, output = sys.argv[1:5]
    graph = onnx.load(source).graph
    config = get_default_config(sys.argv[5] if len(sys.argv) == 6 else "A16W8")
    if "FastFinetune" in (config.extra_options or {}):
        config.extra_options["FastFinetune"].update(DataSize=IMAGES, NumIterations=300)
    if kind == "plate":
        nodes = [node.name for node in graph.node]
        config.nodes_to_exclude = nodes[nodes.index(PLATE_POSTPROCESSING):]
        # Fails on the concat in front of the excluded nodes.
        config.extra_options = {**(config.extra_options or {}), "AlignConcat": False}
    reader = Images(Path(folder), graph.input[0].name, kind == "plate")
    ModelQuantizer(Config(global_quant_config=config)).quantize_model(source, output, reader)


if __name__ == "__main__":
    main()

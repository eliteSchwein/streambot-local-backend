#!/usr/bin/env python3
"""Creates meta/webcam/*_xdna.onnx: the blur models with 16-bit activations and 8-bit weights for AMD NPUs.

Needs Python 3.12 with amd-quark, torch (CPU), onnx, onnxruntime and opencv-python-headless.
Usage: quantize-xdna-models.py face|plate <fp32 model> <folder with calibration JPEGs> <output> [XINT8|XINT8_ADAQUANT]

The committed models were calibrated with 24 COCO val2017 images each (people, vehicles), the plate model for XDNA1
with 32. The models for XDNA1 are XINT8_ADAQUANT (finetuned after the quantization, takes minutes): 98 % of the faces
of the original model instead of 93 % with XINT8, and 97 % of the plates instead of 96 %.
"""
import sys
from pathlib import Path

import cv2
import numpy as np
import onnx
from onnx import TensorProto, helper
from onnxruntime.quantization.calibrate import CalibrationDataReader
from quark.onnx import ModelQuantizer
from quark.onnx.quantization.config import Config
from quark.onnx.quantization.config.custom_config import get_default_config

SIZE = 640
IMAGES = 24
FINETUNE_PLATE_IMAGES = 32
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
    def __init__(self, folder: Path, name: str, plate: bool, count: int = IMAGES) -> None:
        self.files = iter(sorted(folder.glob("*.jpg"))[:count])
        self.name, self.plate = name, plate

    def get_next(self) -> dict | None:
        path = next(self.files, None)
        return None if path is None else {self.name: preprocess(path, self.plate)}


def remove_plate_postprocessing(path: str) -> None:
    """Ends the model at the convolutions whose values `yolo_plates` in src/webcam/blur/detectors.rs turns into boxes:
    AMD's compiler fails on the box decoding and then leaves the whole model to the CPU. Quark also rounds it to
    multiples of 4 pixels with 8 bits, although it is excluded."""
    model = onnx.load(path)
    graph = model.graph
    producers = {output: node for node in graph.node for output in node.output}
    consumers: dict[str, list[onnx.NodeProto]] = {}
    for node in graph.node:
        for tensor in node.input:
            consumers.setdefault(tensor, []).append(node)

    def following(tensor: str, operator: str) -> str:
        return next(node for node in consumers[tensor] if node.op_type == operator).output[0]

    outputs = [
        following(following(f"/model/model.22/{head}.{scale}/{head}.{scale}.2/Conv_output_0", "QuantizeLinear"), "DequantizeLinear")
        for scale in range(3) for head in ("cv2", "cv3")
    ]
    cells = [SIZE // stride for stride in (8, 8, 16, 16, 32, 32)]
    shapes = [[1, 1 if index % 2 else 64, count, count] for index, count in enumerate(cells)]
    # Depth first, so every node comes after the ones it needs.
    nodes, visited, pending = [], set(), [(output, False) for output in reversed(outputs)]
    while pending:
        tensor, inputs_done = pending.pop()
        node = producers.get(tensor)
        if node is None:
            continue
        if inputs_done:
            nodes.append(node)
        elif id(node) not in visited:
            visited.add(id(node))
            pending.append((tensor, True))
            pending += [(name, False) for name in node.input]
    used = {name for node in nodes for name in node.input}
    cut = helper.make_model(
        helper.make_graph(
            nodes, "plates", graph.input,
            [helper.make_tensor_value_info(output, TensorProto.FLOAT, shape) for output, shape in zip(outputs, shapes)],
            [tensor for tensor in graph.initializer if tensor.name in used],
        ),
        opset_imports=model.opset_import, ir_version=model.ir_version, producer_name=model.producer_name,
    )
    cut = onnx.shape_inference.infer_shapes(cut)
    onnx.checker.check_model(cut)
    onnx.save(cut, path)


def main() -> None:
    if len(sys.argv) not in (5, 6) or sys.argv[1] not in ("face", "plate"):
        sys.exit(__doc__)
    kind, source, folder, output = sys.argv[1:5]
    graph = onnx.load(source).graph
    config = get_default_config(sys.argv[5] if len(sys.argv) == 6 else "A16W8")
    images = IMAGES
    if "FastFinetune" in (config.extra_options or {}):
        images = FINETUNE_PLATE_IMAGES if kind == "plate" else IMAGES
        config.extra_options["FastFinetune"].update(DataSize=images, NumIterations=300)
    if kind == "plate":
        nodes = [node.name for node in graph.node]
        config.nodes_to_exclude = nodes[nodes.index(PLATE_POSTPROCESSING):]
        # Fails on the concat in front of the excluded nodes.
        config.extra_options = {**(config.extra_options or {}), "AlignConcat": False}
    reader = Images(Path(folder), graph.input[0].name, kind == "plate", images)
    ModelQuantizer(Config(global_quant_config=config)).quantize_model(source, output, reader)
    if kind == "plate":
        remove_plate_postprocessing(output)


if __name__ == "__main__":
    main()

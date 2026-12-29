# Webcam blur models for AMD NPUs

`packaging/quantize-xdna-models.py` creates these from the models the blur installer downloads, or from the own plate model for XDNA1 (A16W8: 16-bit activations, 8-bit weights; `_xint8`: 8 bits with power-of-two scales, for XDNA1). The plate models end before the box calculation, which AMD's compiler cannot handle; `yolo_plates` in `src/webcam/blur/detectors.rs` does it. The blur worker reads them from here.

| File | Source | License |
| --- | --- | --- |
| `face_yunet_xdna.onnx` | [YuNet 2023mar](https://huggingface.co/opencv/face_detection_yunet) (OpenCV Zoo) | MIT |
| `face_yunet_xdna_xint8.onnx` | the same | MIT |
| `plate_640_xdna_xint8.onnx` | `eu2` of [streambot-plate-model](https://github.com/eliteSchwein/streambot-plate-model): the model below, trained further for European plates with Open Images, UC3M-LP and EU License Plates Images | base model MIT, pictures CC BY; sources and authors are listed there |
| `plate_640_xdna.onnx` | `yolo-v9-t-640-license-plates-end2end` of [open-image-models](https://github.com/ankandrew/open-image-models) | MIT |

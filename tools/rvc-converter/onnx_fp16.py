"""Конвертер ONNX-моделей FP32 -> FP16 (с сохранением FP32 на входах/выходах).

Использует только стандартные пакеты `onnx` и `numpy` (без лишних зависимостей).
Безопасно сохраняет входы `scales` узлов `Resize` в FP32 по спецификации ONNX.
"""

from pathlib import Path
from typing import Set

import numpy as np
import onnx
from onnx import TensorProto, helper, numpy_helper

FP16_MAX = 65504.0


def _to_fp16_array(arr: np.ndarray) -> np.ndarray:
    clipped = np.clip(arr.astype(np.float32, copy=False), -FP16_MAX, FP16_MAX)
    return np.ascontiguousarray(clipped, dtype=np.float16)


def _convert_tensor_proto_to_fp16(tensor: TensorProto) -> None:
    if tensor.data_type != TensorProto.FLOAT:
        return
    arr = numpy_helper.to_array(tensor)
    arr16 = _to_fp16_array(arr)
    new_t = numpy_helper.from_array(arr16, name=tensor.name)
    tensor.CopyFrom(new_t)


def convert_onnx_file_to_fp16(src_path: Path, dst_path: Path) -> Path:
    model = onnx.load(str(src_path))
    graph = model.graph

    # 1. Собираем имена тензоров, которые по спецификации ONNX обязаны оставаться FP32
    #    (например, roi и scales в операторе Resize).
    keep_fp32_names: Set[str] = set()
    for node in graph.node:
        if node.op_type == "Resize":
            for idx in (1, 2):
                if idx < len(node.input) and node.input[idx]:
                    keep_fp32_names.add(node.input[idx])

    # 2. Конвертируем все FLOAT-инициализаторы (кроме keep_fp32_names) в FLOAT16.
    for init in graph.initializer:
        if init.name in keep_fp32_names:
            continue
        if init.data_type == TensorProto.FLOAT:
            _convert_tensor_proto_to_fp16(init)

    # 3. Конвертируем атрибуты узлов: Constant, ConstantOfShape и Cast(to=FLOAT).
    for node in graph.node:
        if node.op_type == "Constant":
            if any(o in keep_fp32_names for o in node.output):
                continue
            for attr in node.attribute:
                if attr.name == "value" and attr.type == onnx.AttributeProto.TENSOR:
                    _convert_tensor_proto_to_fp16(attr.t)
        elif node.op_type == "ConstantOfShape":
            if any(o in keep_fp32_names for o in node.output):
                continue
            for attr in node.attribute:
                if attr.name == "value" and attr.type == onnx.AttributeProto.TENSOR:
                    _convert_tensor_proto_to_fp16(attr.t)
        elif node.op_type == "Cast":
            if any(o in keep_fp32_names for o in node.output):
                continue
            for attr in node.attribute:
                if attr.name == "to" and attr.i == TensorProto.FLOAT:
                    attr.i = TensorProto.FLOAT16

    # 4. Вставляем Cast(FP32 -> FP16) сразу после всех FLOAT-входов графа.
    input_casts = []
    init_names = {init.name for init in graph.initializer}
    float_input_map = {}
    for inp in graph.input:
        if inp.name in init_names or inp.name in keep_fp32_names:
            continue
        if inp.type.tensor_type.elem_type == TensorProto.FLOAT:
            fp16_name = f"{inp.name}__fp16_in"
            float_input_map[inp.name] = fp16_name
            input_casts.append(
                helper.make_node(
                    "Cast",
                    inputs=[inp.name],
                    outputs=[fp16_name],
                    to=TensorProto.FLOAT16,
                    name=f"CastIn_{inp.name}",
                )
            )

    if float_input_map:
        for node in graph.node:
            for i, name in enumerate(node.input):
                if name in float_input_map:
                    node.input[i] = float_input_map[name]
        existing_nodes = list(graph.node)
        del graph.node[:]
        graph.node.extend(input_casts)
        graph.node.extend(existing_nodes)

    # 5. Вставляем Cast(FP16 -> FP32) перед всеми FLOAT-выходами графа.
    float_output_map = {}
    output_casts = []
    for out in graph.output:
        if out.type.tensor_type.elem_type == TensorProto.FLOAT:
            fp16_name = f"{out.name}__fp16_out"
            float_output_map[out.name] = fp16_name
            output_casts.append(
                helper.make_node(
                    "Cast",
                    inputs=[fp16_name],
                    outputs=[out.name],
                    to=TensorProto.FLOAT,
                    name=f"CastOut_{out.name}",
                )
            )

    if float_output_map:
        for node in graph.node:
            for i, name in enumerate(node.output):
                if name in float_output_map:
                    node.output[i] = float_output_map[name]
            for i, name in enumerate(node.input):
                if name in float_output_map:
                    node.input[i] = float_output_map[name]
        graph.node.extend(output_casts)

    del graph.value_info[:]

    dst_path.parent.mkdir(parents=True, exist_ok=True)
    onnx.save(model, str(dst_path))
    onnx.checker.check_model(str(dst_path))
    return dst_path

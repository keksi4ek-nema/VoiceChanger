"""Конвертер FAISS .index -> бинарный формат .vcidx (float16 + IVF CSR кластеры).

Формат .vcidx (little-endian):
  Header (32 байта):
    [0..4]   magic: b"VCIX"
    [4..8]   version: u32 = 1
    [8..12]  dim: u32 (768 для RVC v2, 256 для RVC v1)
    [12..16] n_vectors: u32
    [16..20] n_clusters: u32 (0 = плоский массив; >0 = IVF с центроидами)
    [20..24] dtype: u32 (1 = float16)
    [24..32] reserved: u64 = 0

  Если n_clusters > 0:
    centroids:       [n_clusters, dim] float32
    cluster_offsets: [n_clusters + 1]  uint32 (CSR-смещения в массиве vectors)
    vectors:         [n_vectors, dim]  float16 (отсортированы по кластерам)

  Если n_clusters == 0:
    vectors:         [n_vectors, dim]  float16
"""

import struct
from pathlib import Path
from typing import Dict, Optional, Tuple

import numpy as np

VCIX_MAGIC = b"VCIX"
VCIX_VERSION = 1
DTYPE_F16 = 1


def write_vcidx(
    output_path: Path,
    vectors: np.ndarray,
    centroids: Optional[np.ndarray] = None,
    labels: Optional[np.ndarray] = None,
) -> Dict[str, int]:
    vectors = np.ascontiguousarray(vectors, dtype=np.float32)
    if vectors.ndim != 2:
        raise ValueError(f"Ожидалась 2D матрица векторов, получено {vectors.shape}")

    n_vectors, dim = vectors.shape
    output_path.parent.mkdir(parents=True, exist_ok=True)

    if centroids is not None and labels is not None and len(centroids) > 0:
        centroids = np.ascontiguousarray(centroids, dtype=np.float32)
        n_clusters = int(centroids.shape[0])
        if centroids.shape[1] != dim:
            raise ValueError(f"Размерность центроидов {centroids.shape} != {dim}")

        order = np.argsort(labels, kind="stable")
        sorted_labels = labels[order]
        sorted_vecs_f16 = np.ascontiguousarray(vectors[order], dtype=np.float16)

        counts = np.bincount(sorted_labels, minlength=n_clusters).astype(np.uint32)
        offsets = np.zeros(n_clusters + 1, dtype=np.uint32)
        np.cumsum(counts, out=offsets[1:])

        header = struct.pack(
            "<4sIIIIIQ",
            VCIX_MAGIC,
            VCIX_VERSION,
            dim,
            n_vectors,
            n_clusters,
            DTYPE_F16,
            0,
        )
        assert len(header) == 32

        with open(output_path, "wb") as f:
            f.write(header)
            f.write(centroids.tobytes())
            f.write(offsets.tobytes())
            f.write(sorted_vecs_f16.tobytes())

        return {
            "dim": dim,
            "n_vectors": n_vectors,
            "n_clusters": n_clusters,
            "bytes": output_path.stat().st_size,
        }

    vecs_f16 = np.ascontiguousarray(vectors, dtype=np.float16)
    header = struct.pack(
        "<4sIIIIIQ",
        VCIX_MAGIC,
        VCIX_VERSION,
        dim,
        n_vectors,
        0,
        DTYPE_F16,
        0,
    )
    assert len(header) == 32

    with open(output_path, "wb") as f:
        f.write(header)
        f.write(vecs_f16.tobytes())

    return {
        "dim": dim,
        "n_vectors": n_vectors,
        "n_clusters": 0,
        "bytes": output_path.stat().st_size,
    }


def read_vcidx(path: Path) -> Tuple[Dict[str, int], Optional[np.ndarray], Optional[np.ndarray], np.ndarray]:
    with open(path, "rb") as f:
        header_bytes = f.read(32)
        if len(header_bytes) != 32:
            raise ValueError("Слишком короткий .vcidx файл")
        magic, version, dim, n_vectors, n_clusters, dtype, _ = struct.unpack(
            "<4sIIIIIQ", header_bytes
        )
        if magic != VCIX_MAGIC or version != VCIX_VERSION or dtype != DTYPE_F16:
            raise ValueError(f"Неподдерживаемый заголовок .vcidx: {magic!r}, v={version}, dtype={dtype}")

        centroids = None
        offsets = None
        if n_clusters > 0:
            centroids = np.frombuffer(f.read(n_clusters * dim * 4), dtype=np.float32).reshape(
                n_clusters, dim
            )
            offsets = np.frombuffer(f.read((n_clusters + 1) * 4), dtype=np.uint32)

        vectors = np.frombuffer(f.read(n_vectors * dim * 2), dtype=np.float16).reshape(
            n_vectors, dim
        )

    meta = {"dim": dim, "n_vectors": n_vectors, "n_clusters": n_clusters}
    return meta, centroids, offsets, vectors


def _read_faiss_index_unicode_safe(index_path: Path):
    """Читает FAISS-индекс через Python Unicode WinAPI, избегая бага C++ fopen() на кириллических путях Windows."""
    import faiss

    p = Path(index_path)
    if hasattr(faiss, "deserialize_index"):
        size = p.stat().st_size
        buf = np.empty(size, dtype=np.uint8)
        mv = memoryview(buf)
        with open(p, "rb") as f:
            pos = 0
            while pos < size:
                n = f.readinto(mv[pos:])
                if not n:
                    break
                pos += n
        return faiss.deserialize_index(buf[:pos])
    return faiss.read_index(str(p))


def convert_faiss_index_to_vcidx(index_path: Path, output_path: Path) -> Dict[str, int]:
    import faiss  # импортируется лениво, чтобы не мешать тестам без faiss

    index = _read_faiss_index_unicode_safe(index_path)
    ntotal = int(index.ntotal)
    dim = int(index.d)
    if ntotal <= 0:
        raise ValueError(f"Пустой FAISS-индекс: {index_path}")

    # Пытаемся включить direct_map для reconstruct_n (нужно для IndexIVF).
    try:
        index.make_direct_map()
    except Exception:
        pass

    vectors = index.reconstruct_n(0, ntotal).astype(np.float32, copy=False)

    centroids = None
    labels = None
    try:
        ivf = faiss.extract_index_ivf(index)
        nlist = int(ivf.nlist)
        if nlist > 1 and ivf.quantizer is not None:
            centroids = ivf.quantizer.reconstruct_n(0, nlist).astype(np.float32, copy=False)
            _, lbl = ivf.quantizer.search(vectors, 1)
            labels = lbl.reshape(-1).astype(np.int64)
    except Exception:
        centroids = None
        labels = None

    return write_vcidx(output_path, vectors, centroids=centroids, labels=labels)

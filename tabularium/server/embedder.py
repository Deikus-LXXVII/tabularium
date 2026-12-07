"""ONNX / FastEmbed query and passage embedder with search-priority scheduling."""

import threading
from pathlib import Path

import numpy as np


def truncate_and_normalize(matrix: np.ndarray, dim: int | None = None) -> np.ndarray:
    arr = np.asarray(matrix, dtype=np.float32)
    if arr.ndim == 1:
        if dim and arr.shape[0] > dim:
            arr = arr[:dim]
        norm = float(np.linalg.norm(arr))
        return arr / norm if norm > 0 else arr
    if dim and arr.shape[1] > dim:
        arr = arr[:, :dim]
    norms = np.linalg.norm(arr, axis=1, keepdims=True)
    norms = np.where(norms > 0, norms, 1.0)
    return arr / norms


class FastEmbedder:
    def __init__(
        self,
        model_name: str,
        cache_dir: Path,
        threads: int = 2,
        max_chars: int = 1800,
        vector_dim: int | None = None,
        onnx_repo: str = "",
        onnx_file: str = "",
        max_tokens: int = 512,
        infer_batch_size: int = 8,
    ):
        self.model_name = model_name
        self.cache_dir = cache_dir
        self.threads = threads
        self.max_chars = max_chars
        self.vector_dim = vector_dim
        self.onnx_repo = onnx_repo
        self.onnx_file = onnx_file
        self.max_tokens = max_tokens
        self.infer_batch_size = max(1, infer_batch_size)
        lower = model_name.lower()
        self._is_gemma = "embeddinggemma" in lower
        self._is_e5 = "e5" in lower
        self._is_qwen = "qwen3-embedding" in lower
        self._use_direct_onnx = bool(self._is_gemma and self.onnx_repo and self.onnx_file)
        self._model = None
        self._session = None
        self._tokenizer = None
        self._lock = threading.Lock()
        self._infer_cond = threading.Condition()
        self._infer_busy = False
        self._priority_waiters = 0

    def _acquire_infer(self, priority: bool) -> None:
        with self._infer_cond:
            if priority:
                self._priority_waiters += 1
                try:
                    while self._infer_busy:
                        self._infer_cond.wait()
                    self._infer_busy = True
                finally:
                    self._priority_waiters -= 1
            else:
                while self._infer_busy or self._priority_waiters > 0:
                    self._infer_cond.wait()
                self._infer_busy = True

    def _release_infer(self) -> None:
        with self._infer_cond:
            self._infer_busy = False
            self._infer_cond.notify_all()

    def _ensure_direct_onnx(self):
        if self._session is not None and self._tokenizer is not None:
            return self._session, self._tokenizer
        with self._lock:
            if self._session is None or self._tokenizer is None:
                import onnxruntime as ort
                from huggingface_hub import hf_hub_download
                from huggingface_hub.utils import EntryNotFoundError
                from tokenizers import Tokenizer

                target_dir = self.cache_dir / "direct-onnx" / self.onnx_repo.replace("/", "--")
                target_dir.mkdir(parents=True, exist_ok=True)
                model_path = hf_hub_download(self.onnx_repo, self.onnx_file, local_dir=str(target_dir))
                try:
                    hf_hub_download(self.onnx_repo, f"{self.onnx_file}_data", local_dir=str(target_dir))
                except EntryNotFoundError:
                    pass
                tok_path = hf_hub_download(self.onnx_repo, "tokenizer.json", local_dir=str(target_dir))
                tokenizer = Tokenizer.from_file(tok_path)
                tokenizer.enable_truncation(max_length=self.max_tokens)
                tokenizer.enable_padding(pad_id=0, pad_token="<pad>")
                opts = ort.SessionOptions()
                opts.intra_op_num_threads = self.threads
                opts.inter_op_num_threads = 1
                opts.enable_mem_pattern = False
                opts.enable_cpu_mem_arena = False
                session = ort.InferenceSession(model_path, sess_options=opts, providers=["CPUExecutionProvider"])
                self._tokenizer = tokenizer
                self._session = session
        return self._session, self._tokenizer

    def _ensure_model(self):
        if self._model is not None:
            return self._model
        with self._lock:
            if self._model is None:
                from fastembed import TextEmbedding

                self.cache_dir.mkdir(parents=True, exist_ok=True)
                self._model = TextEmbedding(
                    model_name=self.model_name,
                    cache_dir=str(self.cache_dir),
                    threads=self.threads,
                )
        return self._model

    def _encode_and_run(self, session, tokenizer, batch_texts: list[str], priority: bool = False) -> np.ndarray:
        self._acquire_infer(priority=priority)
        try:
            encs = tokenizer.encode_batch(batch_texts)
            ids = np.array([e.ids for e in encs], dtype=np.int64)
            mask = np.array([e.attention_mask for e in encs], dtype=np.int64)
            raw = session.run(["sentence_embedding"], {"input_ids": ids, "attention_mask": mask})[0]
        finally:
            self._release_infer()
        return truncate_and_normalize(raw, self.vector_dim)

    def _run_direct_onnx(self, texts: list[str], priority: bool = False) -> np.ndarray:
        session, tokenizer = self._ensure_direct_onnx()
        total = len(texts)
        order = sorted(range(total), key=lambda idx: len(texts[idx]))
        outputs: list[np.ndarray | None] = [None] * total
        step = self.infer_batch_size if not priority else 1
        for start in range(0, total, step):
            batch_indices = order[start : start + step]
            batch_texts = [texts[idx] for idx in batch_indices]
            normed = self._encode_and_run(session, tokenizer, batch_texts, priority=priority)
            for pos, orig_idx in enumerate(batch_indices):
                outputs[orig_idx] = normed[pos]
        return np.vstack(outputs)

    def format_passage(self, record: dict) -> str:
        header_parts = []
        if record.get("project_title"):
            header_parts.append(record["project_title"])
        if record.get("kind"):
            header_parts.append(record["kind"])
        if record.get("tool_name"):
            header_parts.append(record["tool_name"])
        if record.get("model"):
            header_parts.append(record["model"])
        title = " | ".join(header_parts) if header_parts else "none"
        body = (record.get("text") or "")[: self.max_chars]
        if self._is_gemma:
            return f"title: {title} | text: {body}"
        combined = f"{title}\n{body}" if title != "none" else body
        if self._is_e5:
            return f"passage: {combined}"
        return combined

    def format_query(self, query_text: str) -> str:
        trimmed = query_text[: self.max_chars]
        if self._is_gemma:
            return f"task: search result | query: {trimmed}"
        if self._is_e5:
            return f"query: {trimmed}"
        if self._is_qwen:
            return f"Instruct: Retrieve relevant coding sessions, tool outputs, and messages\nQuery:{trimmed}"
        return trimmed

    def embed_passages(self, records: list[dict]) -> np.ndarray:
        if not records:
            return np.empty((0, 0), dtype=np.float32)
        texts = [self.format_passage(rec) for rec in records]
        if self._use_direct_onnx:
            return self._run_direct_onnx(texts, priority=False)
        model = self._ensure_model()
        self._acquire_infer(priority=False)
        try:
            vectors = list(model.embed(texts, batch_size=min(len(texts), self.infer_batch_size)))
        finally:
            self._release_infer()
        return truncate_and_normalize(np.vstack(vectors), self.vector_dim)

    def embed_query(self, query_text: str) -> np.ndarray:
        formatted = self.format_query(query_text)
        if self._use_direct_onnx:
            return self._run_direct_onnx([formatted], priority=True)[0]
        model = self._ensure_model()
        self._acquire_infer(priority=True)
        try:
            vector = next(iter(model.embed([formatted], batch_size=1)))
        finally:
            self._release_infer()
        return truncate_and_normalize(np.asarray(vector, dtype=np.float32), self.vector_dim)

"""Embed texts with a multilingual model and keep the vectors, one file a model.

    python3 embed.py CACHE MODEL TEXTS...      TEXTS are files with one text a line
"""
import sys
import time
from pathlib import Path

import numpy as np

ASK = "Instruct: Given what someone typed in a map search box, find the kind of place they want\nQuery: "
MODELS = {
    "e5-small": ("intfloat/multilingual-e5-small", "query: "),
    "granite-97m": ("ibm-granite/granite-embedding-97m-multilingual-r2", ""),
    "granite-311m": ("ibm-granite/granite-embedding-311m-multilingual-r2", ""),
    "harrier-270m": ("microsoft/harrier-oss-v1-270m", ASK),
    "qwen3-0.6b": ("Qwen/Qwen3-Embedding-0.6B", ASK),
    "bge-m3-poi": ("amazon/poiss-bge-m3-retriever", ""),
    "potion-128m": ("minishlab/potion-multilingual-128M", ""),
}


class Vectors:
    def __init__(self, cache, name):
        self.path = Path(cache) / f"{name}.npz"
        self.name = name
        self.at, self.rows = {}, np.zeros((0, 1), np.float16)
        if self.path.exists():
            kept = np.load(self.path, allow_pickle=False)
            self.rows = kept["rows"]
            self.at = {t: i for i, t in enumerate(kept["texts"].tolist())}

    def add(self, texts, threads=3):
        new = sorted({t for t in texts if t not in self.at}, key=len)
        if not new:
            return
        source, prompt = MODELS[self.name]
        started = time.time()
        if self.name.startswith("potion"):
            from model2vec import StaticModel

            rows = StaticModel.from_pretrained(source).encode(new)
        else:
            import torch
            from sentence_transformers import SentenceTransformer

            torch.set_num_threads(threads)
            model = SentenceTransformer(source, device="cpu", model_kwargs={"dtype": torch.float32})
            model.max_seq_length = 64
            rows = model.encode([prompt + t for t in new], batch_size=64, normalize_embeddings=True)
        rows = rows / np.maximum(np.linalg.norm(rows, axis=1, keepdims=True), 1e-9)
        print(f"{self.name}: {len(new)} texts, {len(new) / (time.time() - started):.0f} a second with loading", flush=True)
        old = self.rows if len(self.at) else np.zeros((0, rows.shape[1]), np.float16)
        for t in new:
            self.at[t] = len(self.at)
        self.rows = np.vstack([old, rows.astype(np.float16)])
        np.savez(self.path, texts=np.array(list(self.at)), rows=self.rows)

    def of(self, texts):
        return self.rows[[self.at[t] for t in texts]].astype(np.float32)


if __name__ == "__main__":
    cache, name, *files = sys.argv[1:]
    texts = [t for f in files for t in Path(f).read_text(encoding="utf-8").split("\n") if t]
    Vectors(cache, name).add(texts)

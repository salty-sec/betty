"""Make the tiny test model that the conformance checks run against in CI.

It is a qwen2-architecture model in GGUF form with the Qwen2 vocabulary and a chat template that supports tool calls,
small enough (about 300 MB) to make in seconds. It knows nothing: its layers add nothing, and its output table makes
each token predict the next one in a short chain, so greedy decoding writes "<tool_call>" and a newline over and
over. A server's tool-call grammar turns that into real, structured tool calls, which is all the checks need. It tests
how a server speaks its API, not how good a model is.

Usage:
    python3 make_test_model.py VOCAB_GGUF CHAT_TEMPLATE OUT_GGUF

VOCAB_GGUF is llama.cpp's models/ggml-vocab-qwen2.gguf. Needs the gguf and numpy packages (pip install gguf numpy).
"""

import sys

import gguf
import numpy as np

vocab_path, template_path, out_path = sys.argv[1], sys.argv[2], sys.argv[3]
reader = gguf.GGUFReader(vocab_path)
writer = gguf.GGUFWriter(out_path, "qwen2")

N_EMBD, N_HEAD, N_KV, N_FF, N_LAYER = 256, 4, 2, 256, 2
HEAD_DIM = N_EMBD // N_HEAD


def field_value(field):
    kind = field.types[0]
    if kind == gguf.GGUFValueType.ARRAY:
        if field.types[1] == gguf.GGUFValueType.STRING:
            return [bytes(field.parts[i]).decode("utf-8", errors="replace") for i in field.data]
        return [field.parts[i].tolist()[0] for i in field.data]
    if kind == gguf.GGUFValueType.STRING:
        return bytes(field.parts[field.data[0]]).decode("utf-8")
    return field.parts[field.data[0]].tolist()[0]


# Copy the tokenizer from the vocabulary file.
n_vocab = None
for name, field in reader.fields.items():
    if not name.startswith("tokenizer.") or name == "tokenizer.chat_template":
        continue
    value = field_value(field)
    kind = field.types[0]
    if kind == gguf.GGUFValueType.ARRAY:
        writer.add_array(name, value)
        if name == "tokenizer.ggml.tokens":
            n_vocab = len(value)
    elif kind == gguf.GGUFValueType.STRING:
        writer.add_string(name, value)
    elif kind == gguf.GGUFValueType.UINT32:
        writer.add_uint32(name, value)
    elif kind == gguf.GGUFValueType.INT32:
        writer.add_int32(name, value)
    elif kind == gguf.GGUFValueType.BOOL:
        writer.add_bool(name, value)
    elif kind == gguf.GGUFValueType.FLOAT32:
        writer.add_float32(name, value)

with open(template_path, encoding="utf-8") as f:
    writer.add_chat_template(f.read())
writer.add_name("betty-conformance-test-model")
writer.add_context_length(32768)
writer.add_embedding_length(N_EMBD)
writer.add_block_count(N_LAYER)
writer.add_feed_forward_length(N_FF)
writer.add_head_count(N_HEAD)
writer.add_head_count_kv(N_KV)
writer.add_rope_freq_base(1000000.0)
writer.add_layer_norm_rms_eps(1e-6)
writer.add_file_type(gguf.LlamaFileType.ALL_F32)

rng = np.random.default_rng(1234)


def rand(*shape):
    return (rng.standard_normal(shape) * 0.05).astype(np.float32)


def zeros(*shape):
    return np.zeros(shape, dtype=np.float32)


def ones(n):
    return np.ones(n, dtype=np.float32)


# With the layers adding nothing, the hidden state is the current token's embedding, and the output table decides
# the next token. Most tokens predict themselves; this chain makes "\n" -> "<" -> "tool" -> "_call" -> ">" -> "\n".
embd = rand(n_vocab, N_EMBD)
out = embd.copy()
CHAIN = {198: 27, 27: 14172, 14172: 13429, 13429: 29, 29: 198}
for cur, nxt in CHAIN.items():
    out[nxt] = embd[cur] * 4.0

writer.add_tensor("token_embd.weight", embd)
writer.add_tensor("output_norm.weight", ones(N_EMBD))
writer.add_tensor("output.weight", out)
kv_dim = N_KV * HEAD_DIM
for i in range(N_LAYER):
    p = f"blk.{i}."
    writer.add_tensor(p + "attn_norm.weight", ones(N_EMBD))
    writer.add_tensor(p + "attn_q.weight", rand(N_EMBD, N_EMBD))
    writer.add_tensor(p + "attn_q.bias", rand(N_EMBD))
    writer.add_tensor(p + "attn_k.weight", rand(kv_dim, N_EMBD))
    writer.add_tensor(p + "attn_k.bias", rand(kv_dim))
    writer.add_tensor(p + "attn_v.weight", rand(kv_dim, N_EMBD))
    writer.add_tensor(p + "attn_v.bias", rand(kv_dim))
    writer.add_tensor(p + "attn_output.weight", zeros(N_EMBD, N_EMBD))
    writer.add_tensor(p + "ffn_norm.weight", ones(N_EMBD))
    writer.add_tensor(p + "ffn_gate.weight", rand(N_FF, N_EMBD))
    writer.add_tensor(p + "ffn_up.weight", rand(N_FF, N_EMBD))
    writer.add_tensor(p + "ffn_down.weight", zeros(N_EMBD, N_FF))

writer.write_header_to_file()
writer.write_kv_data_to_file()
writer.write_tensors_to_file()
writer.close()
print(f"wrote {out_path} ({n_vocab} tokens in the vocabulary)")

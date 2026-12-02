#!/usr/bin/env python3
"""
Monday Lite v3 / v3.2 / v3.5 Offline Cloud GPU Trainer (runs exclusively on Colab GPU).

Supports:
  - `MTCN0036` (36F float32, 44 cols)
  - `MTCN036B` (36F float32 + r300 + day_idx, 45 cols)
  - `MTCN0046` (46F v3.5 live collector float32, 55 cols)
  - `MTCN44I8` (44F v3.2 Top-45 cross-venue int8 quantized + 300s dynamic 25-80bp Triple-Barrier labels, 65 bytes/row!)

Architectures:
  - `gru32`      : Siamese Causal GRU-32 (baseline)
  - `tcn`        : Siamese Dilated Causal TCN
  - `ms_convgru` : Siamese Multi-Scale Causal Conv1d (k=3, k=7) -> Causal GRU-48 -> Temporal Attention Pooling

Zero external framework required on Rust side: weights export cleanly to `model_bundle.json`
with explicit `feature_dim`, `active_cols`, `unsigned_cols`, and `cal.min_vol_1m_bps`.
"""

import glob
import gzip
import json
import math
import os
import shutil
import struct
import time

import numpy as np
import torch
import torch.nn as nn
import torch.nn.functional as F

if torch.cuda.is_available():
    torch.backends.cuda.matmul.allow_tf32 = True
    torch.backends.cudnn.allow_tf32 = True

SEQ_LEN = 64
UNSIGNED_IDX_BASE = {18, 20, 28, 29, 32, 33, 34, 35}
UNSIGNED_IDX_V35_46 = UNSIGNED_IDX_BASE | {36}  # F36_RT_OI_Delta_10s in v3.5 only!

MTCN44I8_DTYPE = np.dtype([
    ("meta", "<f4", 5),  # rel_sec, vol_1m, r60, r180, r300
    ("tb", "u1"),        # bit0=tb_long, bit1=tb_short, bit2=tb_valid
    ("z", "i1", 44),     # int8 scaled by 25.0 -> z_f32 = z * 0.04
])
assert MTCN44I8_DTYPE.itemsize == 65


def maybe_reassemble(prefix_glob: str, target_path: str):
    if os.path.exists(target_path):
        return
    parts = sorted(glob.glob(prefix_glob))
    if parts:
        with open(target_path, "wb") as w:
            for p in parts:
                with open(p, "rb") as r:
                    shutil.copyfileobj(r, w)
        print(f"[REASSEMBLED] {target_path} from {len(parts)} chunks", flush=True)


def load_mtcn_tensor(path: str):
    with open(path, "rb") as f:
        head = f.read(2)
        rest = f.read()
    raw = gzip.decompress(head + rest) if head == b"\x1f\x8b" else (head + rest)
    magic = raw[:8]
    num_parts, num_f, seq_len, stride = struct.unpack_from("<IIII", raw, 8)
    assert seq_len == SEQ_LEN, f"Expected SEQ_LEN={SEQ_LEN}, got {seq_len}"

    if magic == b"MTCN44I8":
        off = 24
        parts = []
        for _ in range(num_parts):
            sid, is_val, day_idx, nf = struct.unpack_from("<IIII", raw, off)
            off += 16
            arr = np.frombuffer(raw, dtype=MTCN44I8_DTYPE, count=nf, offset=off).copy()
            off += nf * 65
            parts.append({
                "symbol_id": int(sid),
                "is_val": int(is_val),
                "day_index": int(day_idx),
                "struct_arr": arr,
                "magic": "MTCN44I8",
            })
        return parts, int(num_f), "MTCN44I8"

    if magic == b"MTCN0036":
        row_w, z_off = 44, 8
    elif magic == b"MTCN036B":
        row_w, z_off = 45, 9
    elif magic == b"MTCN0046":
        row_w, z_off = 55, 9
    else:
        raise AssertionError(f"Unsupported MTCN magic: {magic!r}")
    assert z_off + num_f == row_w, f"Header mismatch: z_off={z_off} + num_f={num_f} != row_w={row_w}"
    off = 24
    parts = []
    for _ in range(num_parts):
        sid, is_val, nf = struct.unpack_from("<III", raw, off)
        off += 12
        arr = np.frombuffer(raw, dtype="<f4", count=nf * row_w, offset=off).reshape(nf, row_w).copy()
        off += nf * row_w * 4
        parts.append({
            "symbol_id": int(sid),
            "is_val": int(is_val),
            "frames": arr,
            "row_w": row_w,
            "z_off": z_off,
            "num_f": int(num_f),
            "magic": magic.decode("ascii"),
        })
    return parts, int(num_f), magic.decode("ascii")


def resolve_unsigned_set(n_feat: int, magic: str):
    if magic == "MTCN0046" and n_feat == 46:
        return set(UNSIGNED_IDX_V35_46)
    return {c for c in UNSIGNED_IDX_BASE if c < n_feat}


def make_sign_mask(n_feat: int, unsigned_set=None):
    if unsigned_set is None:
        unsigned_set = UNSIGNED_IDX_V35_46 if n_feat == 46 else UNSIGNED_IDX_BASE
    return torch.tensor(
        [1.0 if c in unsigned_set else -1.0 for c in range(n_feat)],
        dtype=torch.float32,
    ).view(1, n_feat, 1)


class SiameseCausalGru(nn.Module):
    def __init__(self, n_feat=36, hidden_size=32, head_hidden=16, dropout=0.22, unsigned_set=None):
        super().__init__()
        self.register_buffer("sign_mask", make_sign_mask(n_feat, unsigned_set))
        self.gru = nn.GRU(n_feat, hidden_size, num_layers=1, batch_first=True, bias=True)
        self.drop = nn.Dropout(dropout)
        self.fc1 = nn.Linear(hidden_size + n_feat, head_hidden, bias=True)
        self.fc2 = nn.Linear(head_hidden, 3, bias=True)

    def branch(self, seq_c_t):
        out, _ = self.gru(seq_c_t.permute(0, 2, 1).contiguous())
        return self.fc2(F.silu(self.fc1(torch.cat([self.drop(out[:, -1, :]), seq_c_t[:, :, -1]], dim=1))))

    def forward(self, seq_c_t):
        p = self.branch(seq_c_t)
        n = self.branch(seq_c_t * self.sign_mask)
        return torch.stack([0.5 * (p[:, 0] - n[:, 0]), 0.5 * (p[:, 1] + n[:, 2]), 0.5 * (p[:, 2] + n[:, 1])], dim=1)


class SiameseDilatedTcn(nn.Module):
    def __init__(self, n_feat=36, hidden_c=16, head_hidden=16, dilations=(1, 2, 4, 8), dropout=0.18, unsigned_set=None):
        super().__init__()
        self.dilations = list(dilations)
        self.register_buffer("sign_mask", make_sign_mask(n_feat, unsigned_set))
        self.input_proj = nn.Conv1d(n_feat, hidden_c, kernel_size=1, bias=True)
        self.conv1s = nn.ModuleList([nn.Conv1d(hidden_c, hidden_c, kernel_size=3, dilation=d, bias=True) for d in dilations])
        self.conv2s = nn.ModuleList([nn.Conv1d(hidden_c, hidden_c, kernel_size=3, dilation=d, bias=True) for d in dilations])
        self.drop = nn.Dropout(dropout)
        self.fc1 = nn.Linear(hidden_c + n_feat, head_hidden, bias=True)
        self.fc2 = nn.Linear(head_hidden, 3, bias=True)

    def branch(self, seq_c_t):
        x = self.input_proj(seq_c_t)
        for d, c1, c2 in zip(self.dilations, self.conv1s, self.conv2s):
            pad = 2 * d
            u = F.silu(c1(F.pad(x, (pad, 0))))
            x = x + self.drop(F.silu(c2(F.pad(u, (pad, 0)))))
        return self.fc2(F.silu(self.fc1(torch.cat([x[:, :, -1], seq_c_t[:, :, -1]], dim=1))))

    def forward(self, seq_c_t):
        p = self.branch(seq_c_t)
        n = self.branch(seq_c_t * self.sign_mask)
        return torch.stack([0.5 * (p[:, 0] - n[:, 0]), 0.5 * (p[:, 1] + n[:, 2]), 0.5 * (p[:, 2] + n[:, 1])], dim=1)


class SiameseMsConvGru(nn.Module):
    """Multi-Scale Causal Conv1d (k=3, k=7) -> Causal GRU-48 -> Temporal Attention Pooling."""
    def __init__(self, n_feat=44, conv_c=24, hidden_size=48, head_hidden=24, dropout=0.22, unsigned_set=None):
        super().__init__()
        self.register_buffer("sign_mask", make_sign_mask(n_feat, unsigned_set))
        self.conv_k3 = nn.Conv1d(n_feat, conv_c, kernel_size=3, bias=True)
        self.conv_k7 = nn.Conv1d(n_feat, conv_c, kernel_size=7, bias=True)
        self.gru = nn.GRU(2 * conv_c, hidden_size, num_layers=1, batch_first=True, bias=True)
        self.attn = nn.Linear(hidden_size, 1, bias=True)
        self.drop = nn.Dropout(dropout)
        self.fc1 = nn.Linear(2 * hidden_size + n_feat, head_hidden, bias=True)
        self.fc2 = nn.Linear(head_hidden, 3, bias=True)

    def branch(self, seq_c_t):
        c3 = F.silu(self.conv_k3(F.pad(seq_c_t, (2, 0))))
        c7 = F.silu(self.conv_k7(F.pad(seq_c_t, (6, 0))))
        feat = torch.cat([c3, c7], dim=1).permute(0, 2, 1).contiguous()  # [B, T, 2*conv_c]
        h_all, _ = self.gru(feat)  # [B, T, H]
        w = torch.softmax(self.attn(h_all).squeeze(-1), dim=1)  # [B, T]
        h_attn = torch.bmm(w.unsqueeze(1), h_all).squeeze(1)    # [B, H]
        h_last = h_all[:, -1, :]
        fused = torch.cat([self.drop(h_last), self.drop(h_attn), seq_c_t[:, :, -1]], dim=1)
        return self.fc2(F.silu(self.fc1(fused)))

    def forward(self, seq_c_t):
        p = self.branch(seq_c_t)
        n = self.branch(seq_c_t * self.sign_mask)
        return torch.stack([0.5 * (p[:, 0] - n[:, 0]), 0.5 * (p[:, 1] + n[:, 2]), 0.5 * (p[:, 2] + n[:, 1])], dim=1)


def build_buffers_i8(parts, n_feat: int, h_sec: int, recency_hl_days: float, use_triple_barrier: bool, min_vol_train: float, warmup_secs: float, use_spread_mask: bool = False):
    """Memory-lean int8 buffer builder for Top-45/Top-30 multi-day MTCN44I8 tensors (~9-13M rows in <600MB GPU VRAM!)."""
    z_chunks = []
    tr_idx, tr_y, tr_yl, tr_ys, tr_w = [], [], [], [], []
    va_idx, va_ret, va_vol, va_burst, va_tbl, va_tbs, va_sp_ok = [], [], [], [], [], [], []

    ret_col = {60: 2, 180: 3, 300: 4}[h_sec]
    max_tr_day = max((p["day_index"] for p in parts if p["is_val"] == 0), default=0)

    base = 0
    for p in parts:
        arr = p["struct_arr"]
        n = len(arr)
        if n <= SEQ_LEN + 200:
            continue
        meta = arr["meta"]
        tb = arr["tb"]
        z_i8 = np.ascontiguousarray(arr["z"][:, :n_feat], dtype=np.int8)
        z_chunks.append(z_i8)

        rel_sec = meta[:, 0]
        vol = np.clip(meta[:, 1], 4.0, 60.0)
        ret = meta[:, ret_col]
        r300 = meta[:, 4]
        valid = np.arange(SEQ_LEN - 1, n)
        tb_ok = (tb[valid] & 4) != 0 if use_triple_barrier else np.ones(len(valid), dtype=bool)
        sp_ok = ((tb[valid] & 8) != 0) if use_spread_mask else np.ones(len(valid), dtype=bool)
        m_ok = (rel_sec[valid] >= warmup_secs) & np.isfinite(ret[valid]) & tb_ok

        if p["is_val"] == 0:
            if use_spread_mask:
                m_ok = m_ok & sp_ok
            if min_vol_train > 0:
                burst_v = (z_i8[valid, 32].astype(np.float32)) * 0.04
                active_m = ((meta[valid, 1] >= min_vol_train) & (burst_v >= 0.0)) | ((valid % 4) == 0)
                m_ok = m_ok & active_m
            iv = valid[m_ok]
            if len(iv) > 0:
                u = np.clip(ret[iv] / vol[iv], -6.0, 6.0)
                rec_w = (2.0 ** (-(max_tr_day - p["day_index"]) / max(recency_hl_days, 0.5))) if recency_hl_days > 0 else 1.0
                if use_triple_barrier:
                    yl = ((tb[iv] & 1) != 0).astype(np.float32)
                    ys = ((tb[iv] & 2) != 0).astype(np.float32)
                else:
                    yl = (r300[iv] >= 25.0).astype(np.float32)
                    ys = (r300[iv] <= -25.0).astype(np.float32)
                burst_iv = (z_i8[iv, 32].astype(np.float32)) * 0.04
                vol_boost = np.where((meta[iv, 1] >= max(min_vol_train, 8.0)) & (burst_iv >= 0.25), 1.35, 0.70)
                tr_idx.append(iv + base)
                tr_y.append(u.astype(np.float32))
                tr_yl.append(yl)
                tr_ys.append(ys)
                tr_w.append((np.clip(0.5 + 0.5 * np.abs(u), 0.5, 3.0) * rec_w * vol_boost).astype(np.float32))
        else:
            iv = valid[m_ok]
            if len(iv) > 0:
                va_idx.append(iv + base)
                va_ret.append(ret[iv].astype(np.float32))
                va_vol.append(vol[iv].astype(np.float32))
                va_burst.append((z_i8[iv, 32].astype(np.float32)) * 0.04)
                va_tbl.append(((tb[iv] & 1) != 0).astype(np.float32))
                va_tbs.append(((tb[iv] & 2) != 0).astype(np.float32))
                va_sp_ok.append(((tb[iv] & 8) != 0) if use_spread_mask else np.ones(len(iv), dtype=bool))
        base += n

    return (
        np.concatenate(z_chunks, axis=0),
        np.concatenate(tr_idx),
        np.concatenate(tr_y),
        np.concatenate(tr_yl),
        np.concatenate(tr_ys),
        np.concatenate(tr_w),
        np.concatenate(va_idx),
        np.concatenate(va_ret),
        np.concatenate(va_vol),
        np.concatenate(va_burst),
        np.concatenate(va_tbl),
        np.concatenate(va_tbs),
        np.concatenate(va_sp_ok),
    )


def build_buffers_f32(parts, n_feat: int, target_col: int, hurdle_bps: float, recency_hl_days: float, warmup_secs: float):
    z_chunks = []
    tr_idx, tr_y, tr_yl, tr_ys, tr_w = [], [], [], [], []
    va_idx, va_ret, va_vol, va_burst = [], [], [], []

    max_tr_day = 0.0
    for p in parts:
        if p["is_val"] == 0 and p["z_off"] == 9 and len(p["frames"]) > 0:
            max_tr_day = max(max_tr_day, float(np.max(p["frames"][:, 8])))

    base = 0
    for p in parts:
        fr = p["frames"]
        z_off = p["z_off"]
        n = fr.shape[0]
        if n <= SEQ_LEN + 100:
            continue
        rel_sec = fr[:, 0]
        vol = np.clip(fr[:, 1], 4.0, 60.0)
        ret = fr[:, target_col]
        z_chunks.append(np.ascontiguousarray(fr[:, z_off : z_off + n_feat], dtype=np.float32))
        valid = np.arange(SEQ_LEN - 1, n)
        m_ok = (rel_sec[valid] >= warmup_secs) & np.isfinite(ret[valid])
        if p["is_val"] == 0:
            iv = valid[m_ok]
            if len(iv) > 0:
                u = np.clip(ret[iv] / vol[iv], -6.0, 6.0)
                if z_off == 9 and recency_hl_days > 0:
                    day_arr = fr[iv, 8]
                    rec_w = np.power(2.0, -(max_tr_day - day_arr) / max(recency_hl_days, 0.5))
                else:
                    rec_w = np.ones(len(iv), dtype=np.float32)
                tr_idx.append(iv + base)
                tr_y.append(u.astype(np.float32))
                tr_yl.append((ret[iv] >= hurdle_bps).astype(np.float32))
                tr_ys.append((ret[iv] <= -hurdle_bps).astype(np.float32))
                tr_w.append((np.clip(0.5 + 0.5 * np.abs(u), 0.5, 3.0) * rec_w).astype(np.float32))
        else:
            iv = valid[m_ok]
            if len(iv) > 0:
                va_idx.append(iv + base)
                va_ret.append(ret[iv].astype(np.float32))
                va_vol.append(vol[iv].astype(np.float32))
                va_burst.append(fr[iv, z_off + 32].astype(np.float32))
        base += n
    return (
        np.concatenate(z_chunks, axis=0),
        np.concatenate(tr_idx),
        np.concatenate(tr_y),
        np.concatenate(tr_yl),
        np.concatenate(tr_ys),
        np.concatenate(tr_w),
        np.concatenate(va_idx),
        np.concatenate(va_ret),
        np.concatenate(va_vol),
        np.concatenate(va_burst),
    )


def fetch_seq(z_gpu, idx_batch, offsets, is_i8: bool):
    seq = z_gpu[idx_batch.unsqueeze(1) + offsets.unsqueeze(0)].permute(0, 2, 1).contiguous()
    return seq.float() * 0.04 if is_i8 else seq


def eval_val(model, z_gpu, offsets, va_idx_gpu, va_ret, va_vol, is_i8: bool):
    model.eval()
    n = len(va_idx_gpu)
    u_out = np.empty(n, dtype=np.float32)
    pl_out = np.empty(n, dtype=np.float32)
    ps_out = np.empty(n, dtype=np.float32)
    with torch.no_grad():
        for st in range(0, n, 4096):
            ed = min(st + 4096, n)
            b = va_idx_gpu[st:ed]
            seq_c_t = fetch_seq(z_gpu, b, offsets, is_i8)
            out3 = model(seq_c_t)
            u_out[st:ed] = torch.clamp(out3[:, 0], -8.0, 8.0).cpu().numpy()
            pl_out[st:ed] = torch.sigmoid(out3[:, 1]).cpu().numpy()
            ps_out[st:ed] = torch.sigmoid(out3[:, 2]).cpu().numpy()
    u_true = va_ret / va_vol
    ic = float(np.corrcoef(u_out, u_true)[0, 1]) if np.std(u_out) > 1e-6 else 0.0
    q99 = float(np.quantile(np.abs(u_out), 0.99))
    sel = np.abs(u_out) >= q99
    top1 = float(np.mean(np.sign(u_out[sel]) * va_ret[sel])) if sel.any() else 0.0
    return ic, top1, u_out, pl_out, ps_out


def calibrate_thresholds(u_out, pl_out, ps_out, va_ret, va_vol, va_burst, maker_fee_bps, min_vol_gate=0.0, max_spread_bps=0.0, va_sp_ok=None, burst_grid=(0.0,)):
    x = u_out * va_vol
    mult = float(np.clip(np.dot(x, va_ret) / (np.dot(x, x) + 1e-6), 2.5, 14.0))
    scaled = np.abs(x * mult)
    pe = np.abs(pl_out - ps_out)
    pdir = np.where(u_out >= 0.0, pl_out, ps_out)
    dir_ret = np.sign(u_out) * va_ret - 2.0 * maker_fee_bps
    vol_ok = (va_vol >= min_vol_gate) if min_vol_gate > 0 else np.ones(len(va_vol), dtype=bool)
    sp_ok = va_sp_ok if va_sp_ok is not None else np.ones(len(va_vol), dtype=bool)
    base_ok = vol_ok & sp_ok
    min_cnt = max(25, min(100, int(len(va_ret) // 1200)))

    best_sc = -1e18
    best = {
        "u_thresh": 0.45,
        "prob_edge": 0.14,
        "prob_floor": 0.25,
        "bps_hurdle": 22.0,
        "pred_bps_mult": round(mult, 4),
        "min_vol_1m_bps": round(float(min_vol_gate), 2),
        "max_spread_bps": round(float(max_spread_bps), 2),
        "min_vol_burst_z": round(float(burst_grid[0]), 2),
        "val_avg_bps": 0.0,
        "val_wr": 0.0,
        "val_n": 0,
    }
    u_qs = [float(np.quantile(np.abs(u_out[base_ok]) if base_ok.any() else np.abs(u_out), q)) for q in (0.975, 0.988, 0.994, 0.997)]
    bps_grid = (14.0, 18.0, 24.0, 30.0) if maker_fee_bps >= 1.5 else (12.0, 16.0, 20.0, 24.0)
    for vb_th in burst_grid:
        vb_ok = base_ok & (va_burst >= vb_th)
        for u_th in u_qs:
            for pe_th in (0.10, 0.15, 0.20, 0.26):
                for pf_th in (0.25, 0.35):
                    for bps_h in bps_grid:
                        mask = (
                            (np.abs(u_out) >= u_th)
                            & (pe >= pe_th)
                            & (pdir >= pf_th)
                            & (scaled >= bps_h)
                            & vb_ok
                        )
                        cnt = int(mask.sum())
                        if cnt < min_cnt:
                            continue
                        r = dir_ret[mask]
                        avg = float(r.mean())
                        wr = float((r > 0.0).mean())
                        sc = avg * math.sqrt(min(cnt, 2500))
                        if sc > best_sc:
                            best_sc = sc
                            best = {
                                "u_thresh": round(u_th, 4),
                                "prob_edge": pe_th,
                                "prob_floor": pf_th,
                                "bps_hurdle": bps_h,
                                "pred_bps_mult": round(mult, 4),
                                "min_vol_1m_bps": round(float(min_vol_gate), 2),
                                "max_spread_bps": round(float(max_spread_bps), 2),
                                "min_vol_burst_z": round(float(vb_th), 2),
                                "val_avg_bps": round(avg, 3),
                                "val_wr": round(wr, 4),
                                "val_n": cnt,
                            }
    return best


def main():
    maybe_reassemble("/content/dev44_part_*", "/content/dev_44f.bin.gz")
    maybe_reassemble("/content/dev46_part_*", "/content/dev_46f.bin.gz")
    maybe_reassemble("/content/dev36_part_*", "/content/dev_36f.bin.gz")
    if os.path.exists("/content/dev_44f.bin.gz"):
        tensor_path = "/content/dev_44f.bin.gz"
    elif os.path.exists("/content/dev_46f.bin.gz"):
        tensor_path = "/content/dev_46f.bin.gz"
    else:
        tensor_path = "/content/dev_36f.bin.gz"

    cfg = json.load(open("/content/train_cfg.json", "r", encoding="utf-8"))
    device = torch.device("cuda" if torch.cuda.is_available() else "cpu")
    gpu_name = torch.cuda.get_device_name(0) if device.type == "cuda" else "CPU"
    print(f"[MONDAY LITE v3.2/v3.5 GPU TRAINER] device={gpu_name} tensor={tensor_path} cfg={cfg}", flush=True)

    parts, raw_n_feat, magic = load_mtcn_tensor(tensor_path)
    n_feat = int(cfg.get("max_feat_dim", raw_n_feat))
    assert 1 <= n_feat <= raw_n_feat
    unsigned_set = resolve_unsigned_set(n_feat, magic)
    h_sec = int(cfg["horizon_secs"])
    mf = float(cfg["maker_fee_bps"])
    rec_hl = float(cfg.get("recency_half_life_days", 4.0))
    warmup_secs = float(cfg.get("warmup_secs", 900.0))
    min_vol_gate = float(cfg.get("min_vol_1m_bps", 0.0))
    max_spread_bps = float(cfg.get("max_spread_bps", 0.0))
    burst_grid = tuple(float(x) for x in cfg.get("vol_burst_grid", [0.0]))
    use_tb = bool(cfg.get("use_triple_barrier", magic == "MTCN44I8"))
    is_i8 = magic == "MTCN44I8"

    va_sp_ok = None
    if is_i8:
        tcol = {60: 2, 180: 3, 300: 4}[h_sec]
        z_all, tr_idx, tr_y, tr_yl, tr_ys, tr_w, va_idx, va_ret, va_vol, va_burst, va_tbl, va_tbs, va_sp_ok = build_buffers_i8(
            parts, n_feat, h_sec, rec_hl, use_tb, min_vol_gate, warmup_secs, use_spread_mask=(max_spread_bps > 0.0)
        )
        print(
            f"[DATA MTCN44I8] n_feat={n_feat} | train={len(tr_idx):,} (tb_L={tr_yl.mean():.3f}, tb_S={tr_ys.mean():.3f}) | val={len(va_idx):,} (sp_ok={va_sp_ok.mean():.3f}) | parts={len(parts)}",
            flush=True,
        )
    else:
        z_off = parts[0]["z_off"]
        tcol = {15: 2, 60: 3, 180: 4, 300: 5}[h_sec] if z_off == 9 else (4 if h_sec == 60 else 5)
        hurdle = float(cfg.get("cls_hurdle_bps", 20.0 if h_sec >= 180 else 12.0))
        z_all, tr_idx, tr_y, tr_yl, tr_ys, tr_w, va_idx, va_ret, va_vol, va_burst = build_buffers_f32(
            parts, n_feat, tcol, hurdle, rec_hl, warmup_secs
        )
        print(f"[DATA {magic}] n_feat={n_feat} | train={len(tr_idx):,} | val={len(va_idx):,} | parts={len(parts)}", flush=True)

    # Subsample huge Top-45 train index per epoch cleanly on GPU (up to max_steps_per_epoch batches)
    z_gpu = torch.from_numpy(z_all).to(device)
    offsets = torch.arange(-(SEQ_LEN - 1), 1, device=device, dtype=torch.int64)
    tr_idx_gpu = torch.from_numpy(tr_idx).to(device)
    tr_y_gpu = torch.from_numpy(tr_y).to(device)
    tr_yl_gpu = torch.from_numpy(tr_yl).to(device)
    tr_ys_gpu = torch.from_numpy(tr_ys).to(device)
    tr_w_gpu = torch.from_numpy(tr_w).to(device)
    va_idx_gpu = torch.from_numpy(va_idx).to(device)

    arch = cfg["arch"]
    epochs = int(cfg["epochs"])
    seeds = [int(s) for s in cfg["seeds"]]
    max_batches_per_ep = int(cfg.get("max_batches_per_epoch", 1500))
    cls_weight = float(cfg.get("cls_weight", 0.55 if use_tb else 0.35))

    members = []
    seed_metrics = []
    ens_u = np.zeros(len(va_idx), dtype=np.float64)
    ens_pl = np.zeros(len(va_idx), dtype=np.float64)
    ens_ps = np.zeros(len(va_idx), dtype=np.float64)

    for seed in seeds:
        t0 = time.time()
        torch.manual_seed(seed)
        np.random.seed(seed)
        if arch == "gru32":
            model = SiameseCausalGru(n_feat=n_feat, hidden_size=32, head_hidden=16, dropout=0.22, unsigned_set=unsigned_set).to(device)
        elif arch == "ms_convgru":
            model = SiameseMsConvGru(n_feat=n_feat, conv_c=24, hidden_size=48, head_hidden=24, dropout=0.22, unsigned_set=unsigned_set).to(device)
        else:
            model = SiameseDilatedTcn(n_feat=n_feat, hidden_c=16, head_hidden=16, dropout=0.18, unsigned_set=unsigned_set).to(device)

        opt = torch.optim.AdamW(model.parameters(), lr=9.5e-4, weight_decay=4.0e-2)
        sched = torch.optim.lr_scheduler.CosineAnnealingLR(opt, T_max=epochs, eta_min=1.2e-4)

        best_sc, best_ic, best_top1, best_st = -1e9, -1e9, 0.0, None
        n_tr = len(tr_idx)
        bs = 2048
        for ep in range(1, epochs + 1):
            model.train()
            perm = torch.randperm(n_tr, device=device)
            limit = min(n_tr - bs + 1, max_batches_per_ep * bs)
            for st in range(0, limit, bs):
                sel = perm[st : st + bs]
                b = tr_idx_gpu[sel]
                seq_c_t = fetch_seq(z_gpu, b, offsets, is_i8)
                seq_c_t = seq_c_t + 0.06 * torch.randn_like(seq_c_t)
                opt.zero_grad(set_to_none=True)
                out = model(seq_c_t)
                l_reg = (F.huber_loss(out[:, 0], tr_y_gpu[sel], delta=1.2, reduction="none") * tr_w_gpu[sel]).mean()
                l_cls = 0.5 * (
                    (F.binary_cross_entropy_with_logits(out[:, 1], tr_yl_gpu[sel], reduction="none") * tr_w_gpu[sel]).mean()
                    + (F.binary_cross_entropy_with_logits(out[:, 2], tr_ys_gpu[sel], reduction="none") * tr_w_gpu[sel]).mean()
                )
                (l_reg + cls_weight * l_cls).backward()
                torch.nn.utils.clip_grad_norm_(model.parameters(), 1.5)
                opt.step()
            sched.step()
            ic, top1, _, _, _ = eval_val(model, z_gpu, offsets, va_idx_gpu, va_ret, va_vol, is_i8)
            comp = ic * 100.0 + 0.35 * top1
            print(f"  [seed={seed}] Ep {ep}/{epochs} | val_IC={ic:+.4f} | top1%={top1:+.2f} bps | comp={comp:+.2f}", flush=True)
            if comp > best_sc:
                best_sc, best_ic, best_top1 = comp, ic, top1
                best_st = {k: v.detach().cpu().clone() for k, v in model.state_dict().items()}

        model.load_state_dict(best_st)
        ic, top1, u_va, pl_va, ps_va = eval_val(model, z_gpu, offsets, va_idx_gpu, va_ret, va_vol, is_i8)
        ens_u += u_va / len(seeds)
        ens_pl += pl_va / len(seeds)
        ens_ps += ps_va / len(seeds)
        members.append({k: v.float().tolist() for k, v in best_st.items()})
        seed_metrics.append({"seed": seed, "val_ic": round(ic, 4), "top1_bps": round(top1, 2), "wall_secs": round(time.time() - t0, 1)})

    u_true = va_ret / va_vol
    ens_ic = float(np.corrcoef(ens_u, u_true)[0, 1]) if np.std(ens_u) > 1e-6 else 0.0
    q99 = float(np.quantile(np.abs(ens_u), 0.99))
    sel = np.abs(ens_u) >= q99
    ens_top1 = float(np.mean(np.sign(ens_u[sel]) * va_ret[sel])) if sel.any() else 0.0
    cal = calibrate_thresholds(
        ens_u, ens_pl, ens_ps, va_ret, va_vol, va_burst, mf,
        min_vol_gate=min_vol_gate, max_spread_bps=max_spread_bps, va_sp_ok=va_sp_ok, burst_grid=burst_grid,
    )
    print(f"[ENSEMBLE ({len(seeds)}x, {arch}, {n_feat}F)] val_IC={ens_ic:+.4f} | top1%={ens_top1:+.2f} bps | cal={cal}", flush=True)

    bundle = {
        "name": cfg["experiment_id"],
        "arch": arch,
        "feature_dim": n_feat,
        "active_cols": list(range(n_feat)),
        "unsigned_cols": sorted(unsigned_set),
        "target_col": tcol,
        "cal": cal,
        "exit_cal": None,
        "ensemble_members": members,
        "exit_weights": None,
    }
    with open("/content/model_bundle.json", "w", encoding="utf-8") as f:
        json.dump(bundle, f)
    metrics = {
        "gpu": gpu_name,
        "experiment_id": cfg["experiment_id"],
        "arch": arch,
        "feature_dim": n_feat,
        "train_rows": int(len(tr_idx)),
        "val_rows": int(len(va_idx)),
        "ensemble_val_ic": round(ens_ic, 4),
        "ensemble_top1_bps": round(ens_top1, 2),
        "cal": cal,
        "seeds": seed_metrics,
    }
    with open("/content/train_metrics.json", "w", encoding="utf-8") as f:
        json.dump(metrics, f, indent=2)
    print("[GPU TRAINING COMPLETE]", flush=True)


if __name__ == "__main__":
    main()

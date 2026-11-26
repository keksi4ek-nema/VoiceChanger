"""DirectML-оптимизированная ONNX-реализация архитектур RVC v1/v2 (dml_v2).

Оптимизации под DirectML (без единого CPU-фолбэка внутри графа):
1. `Flip` в `ResidualCouplingBlock` использует `index_select` -> ONNX `Gather(axis=1)`
   вместо `Slice(step=-1)` (который DirectML не поддерживает).
2. `GeneratorNSF` принимает готовый тензор возбуждения `har` (`[B, T*hop, 1]`),
   вычисляемый в Rust за ~0.05 мс, что полностью убирает `Upsample(480)`, `Mod`,
   `CumSum` и неподдерживаемый в DirectML `RandomNormalLike`.
3. Относительное внимание в `MultiHeadAttention` использует строго 4D `MatMul` и
   общие индексные таблицы `rel_k_idx`/`rel_v_idx`, вычисляемые 1 раз на весь `Encoder`.
4. Для батча `B=1` без паддинга убраны лишние `sequence_mask` и `attn_mask`.
"""

import math
from typing import List, Optional, Tuple

import torch
from torch import nn
from torch.nn import Conv1d, ConvTranspose1d
from torch.nn import functional as F
from torch.nn.utils import remove_weight_norm, weight_norm

LRELU_SLOPE = 0.1


def get_padding(kernel_size: int, dilation: int = 1) -> int:
    return int((kernel_size * dilation - dilation) / 2)


def fused_add_tanh_sigmoid_multiply(
    input_a: torch.Tensor, input_b: torch.Tensor, n_channels: int
) -> torch.Tensor:
    in_act = input_a + input_b
    t_act = torch.tanh(in_act[:, :n_channels, :])
    s_act = torch.sigmoid(in_act[:, n_channels:, :])
    return t_act * s_act


class LayerNorm(nn.Module):
    def __init__(self, channels: int, eps: float = 1e-5):
        super().__init__()
        self.channels = channels
        self.eps = eps
        self.gamma = nn.Parameter(torch.ones(channels))
        self.beta = nn.Parameter(torch.zeros(channels))

    def forward(self, x: torch.Tensor) -> torch.Tensor:
        x = x.transpose(1, -1)
        x = F.layer_norm(x, (self.channels,), self.gamma, self.beta, self.eps)
        return x.transpose(1, -1)


class MultiHeadAttention(nn.Module):
    def __init__(
        self,
        channels: int,
        out_channels: int,
        n_heads: int,
        p_dropout: float = 0.0,
        window_size: Optional[int] = None,
        heads_share: bool = True,
    ):
        super().__init__()
        assert channels % n_heads == 0
        self.channels = channels
        self.out_channels = out_channels
        self.n_heads = n_heads
        self.p_dropout = p_dropout
        self.window_size = window_size
        self.heads_share = heads_share
        self.k_channels = channels // n_heads

        self.conv_q = nn.Conv1d(channels, channels, 1)
        self.conv_k = nn.Conv1d(channels, channels, 1)
        self.conv_v = nn.Conv1d(channels, channels, 1)
        self.conv_o = nn.Conv1d(channels, out_channels, 1)

        if window_size is not None:
            n_heads_rel = 1 if heads_share else n_heads
            rel_stddev = self.k_channels ** -0.5
            self.emb_rel_k = nn.Parameter(
                torch.randn(n_heads_rel, window_size * 2 + 1, self.k_channels) * rel_stddev
            )
            self.emb_rel_v = nn.Parameter(
                torch.randn(n_heads_rel, window_size * 2 + 1, self.k_channels) * rel_stddev
            )

    def forward(
        self,
        x: torch.Tensor,
        c: torch.Tensor,
        rel_k_idx: Optional[torch.Tensor] = None,
        rel_v_idx: Optional[torch.Tensor] = None,
    ) -> torch.Tensor:
        q = self.conv_q(x)
        k = self.conv_k(c)
        v = self.conv_v(c)
        x = self._attention(q, k, v, rel_k_idx=rel_k_idx, rel_v_idx=rel_v_idx)
        return self.conv_o(x)

    def _attention(
        self,
        query: torch.Tensor,
        key: torch.Tensor,
        value: torch.Tensor,
        rel_k_idx: Optional[torch.Tensor] = None,
        rel_v_idx: Optional[torch.Tensor] = None,
    ) -> torch.Tensor:
        b, d, t_s = key.size()
        t_t = query.size(2)

        query = query.view(b, self.n_heads, self.k_channels, t_t).transpose(2, 3)
        key = key.view(b, self.n_heads, self.k_channels, t_s).transpose(2, 3)
        value = value.view(b, self.n_heads, self.k_channels, t_s).transpose(2, 3)

        scale = 1.0 / math.sqrt(self.k_channels)
        q_scaled = query * scale
        scores = torch.matmul(q_scaled, key.transpose(-2, -1))

        if self.window_size is not None and rel_k_idx is not None:
            emb_k_pad = F.pad(self.emb_rel_k, (0, 0, 0, 1))
            rel_logits_all = torch.matmul(
                q_scaled,
                emb_k_pad.unsqueeze(0).transpose(-2, -1),
            )
            rel_scores = torch.gather(rel_logits_all, dim=-1, index=rel_k_idx)
            scores = scores + rel_scores

        p_attn = F.softmax(scores, dim=-1)
        output = torch.matmul(p_attn, value)

        if self.window_size is not None and rel_v_idx is not None:
            p_pad = F.pad(p_attn, (0, 1))
            p_rel = torch.gather(p_pad, dim=-1, index=rel_v_idx)
            rel_out = torch.matmul(p_rel, self.emb_rel_v.unsqueeze(0))
            output = output + rel_out

        output = output.transpose(2, 3).contiguous().view(b, d, t_t)
        return output


class FFN(nn.Module):
    def __init__(
        self,
        in_channels: int,
        out_channels: int,
        filter_channels: int,
        kernel_size: int,
        p_dropout: float = 0.0,
    ):
        super().__init__()
        self.kernel_size = kernel_size
        self.conv_1 = nn.Conv1d(in_channels, filter_channels, kernel_size)
        self.conv_2 = nn.Conv1d(filter_channels, out_channels, kernel_size)

    def _same_pad(self, x: torch.Tensor) -> torch.Tensor:
        if self.kernel_size == 1:
            return x
        pad_l = (self.kernel_size - 1) // 2
        pad_r = self.kernel_size // 2
        return F.pad(x, (pad_l, pad_r))

    def forward(self, x: torch.Tensor) -> torch.Tensor:
        x = self.conv_1(self._same_pad(x))
        x = torch.relu(x)
        x = self.conv_2(self._same_pad(x))
        return x


class Encoder(nn.Module):
    def __init__(
        self,
        hidden_channels: int,
        filter_channels: int,
        n_heads: int,
        n_layers: int,
        kernel_size: int = 1,
        p_dropout: float = 0.0,
        window_size: int = 10,
    ):
        super().__init__()
        self.n_layers = n_layers
        self.n_heads = n_heads
        self.window_size = window_size
        self.attn_layers = nn.ModuleList()
        self.norm_layers_1 = nn.ModuleList()
        self.ffn_layers = nn.ModuleList()
        self.norm_layers_2 = nn.ModuleList()

        for _ in range(n_layers):
            self.attn_layers.append(
                MultiHeadAttention(
                    hidden_channels,
                    hidden_channels,
                    n_heads,
                    p_dropout=p_dropout,
                    window_size=window_size,
                )
            )
            self.norm_layers_1.append(LayerNorm(hidden_channels))
            self.ffn_layers.append(
                FFN(
                    hidden_channels,
                    hidden_channels,
                    filter_channels,
                    kernel_size,
                    p_dropout=p_dropout,
                )
            )
            self.norm_layers_2.append(LayerNorm(hidden_channels))

    def forward(self, x: torch.Tensor) -> torch.Tensor:
        b, _, t_s = x.size()
        w = self.window_size
        pos = torch.arange(t_s, device=x.device, dtype=torch.long)

        # Вычисляем индексные таблицы относительного внимания ОДИН раз для всех 6 слоёв.
        diff = pos.unsqueeze(0) - pos.unsqueeze(1)
        in_range = (diff >= -w) & (diff <= w)
        zero_slot = torch.full_like(diff, 2 * w + 1)
        rel_k_idx = (
            torch.where(in_range, diff + w, zero_slot)
            .unsqueeze(0)
            .unsqueeze(0)
            .expand(b, self.n_heads, -1, -1)
        )

        offsets = torch.arange(-w, w + 1, device=x.device, dtype=torch.long).unsqueeze(0)
        cols = pos.unsqueeze(1) + offsets
        valid = (cols >= 0) & (cols < t_s)
        pad_col = torch.zeros_like(cols) + t_s
        rel_v_idx = (
            torch.where(valid, cols, pad_col)
            .unsqueeze(0)
            .unsqueeze(0)
            .expand(b, self.n_heads, -1, -1)
        )

        for i in range(self.n_layers):
            y = self.attn_layers[i](x, x, rel_k_idx=rel_k_idx, rel_v_idx=rel_v_idx)
            x = self.norm_layers_1[i](x + y)
            y = self.ffn_layers[i](x)
            x = self.norm_layers_2[i](x + y)
        return x


class TextEncoder(nn.Module):
    def __init__(
        self,
        in_channels: int,
        out_channels: int,
        hidden_channels: int,
        filter_channels: int,
        n_heads: int,
        n_layers: int,
        kernel_size: int,
        p_dropout: float,
        f0: bool = True,
    ):
        super().__init__()
        self.out_channels = out_channels
        self.hidden_channels = hidden_channels
        self.f0 = f0

        self.emb_phone = nn.Linear(in_channels, hidden_channels)
        self.lrelu = nn.LeakyReLU(0.1, inplace=True)
        if f0:
            self.emb_pitch = nn.Embedding(256, hidden_channels)
        self.encoder = Encoder(
            hidden_channels,
            filter_channels,
            n_heads,
            n_layers,
            kernel_size,
            p_dropout,
            window_size=10,
        )
        self.proj = nn.Conv1d(hidden_channels, out_channels * 2, 1)

    def forward(
        self,
        phone: torch.Tensor,
        pitch: Optional[torch.Tensor],
    ) -> Tuple[torch.Tensor, torch.Tensor]:
        if self.f0 and pitch is not None:
            x = self.emb_phone(phone) + self.emb_pitch(pitch)
        else:
            x = self.emb_phone(phone)
        x = x * math.sqrt(self.hidden_channels)
        x = self.lrelu(x)
        x = torch.transpose(x, 1, -1)
        x = self.encoder(x)
        stats = self.proj(x)
        m, logs = torch.split(stats, self.out_channels, dim=1)
        return m, logs


class WN(nn.Module):
    def __init__(
        self,
        hidden_channels: int,
        kernel_size: int,
        dilation_rate: int,
        n_layers: int,
        gin_channels: int = 0,
        p_dropout: float = 0.0,
    ):
        super().__init__()
        self.hidden_channels = hidden_channels
        self.n_layers = n_layers
        self.gin_channels = gin_channels
        self.in_layers = nn.ModuleList()
        self.res_skip_layers = nn.ModuleList()

        if gin_channels != 0:
            self.cond_layer = weight_norm(
                nn.Conv1d(gin_channels, 2 * hidden_channels * n_layers, 1), name="weight"
            )

        for i in range(n_layers):
            dilation = dilation_rate ** i
            padding = int((kernel_size * dilation - dilation) / 2)
            in_layer = weight_norm(
                nn.Conv1d(
                    hidden_channels,
                    2 * hidden_channels,
                    kernel_size,
                    dilation=dilation,
                    padding=padding,
                ),
                name="weight",
            )
            self.in_layers.append(in_layer)

            res_skip_channels = hidden_channels if i == n_layers - 1 else 2 * hidden_channels
            res_skip_layer = weight_norm(
                nn.Conv1d(hidden_channels, res_skip_channels, 1), name="weight"
            )
            self.res_skip_layers.append(res_skip_layer)

    def forward(
        self, x: torch.Tensor, g: Optional[torch.Tensor] = None
    ) -> torch.Tensor:
        output = torch.zeros_like(x)
        if g is not None:
            g = self.cond_layer(g)

        for i in range(self.n_layers):
            x_in = self.in_layers[i](x)
            if g is not None:
                cond_offset = i * 2 * self.hidden_channels
                g_l = g[:, cond_offset : cond_offset + 2 * self.hidden_channels, :]
            else:
                g_l = torch.zeros_like(x_in)

            acts = fused_add_tanh_sigmoid_multiply(x_in, g_l, self.hidden_channels)
            res_skip_acts = self.res_skip_layers[i](acts)

            if i < self.n_layers - 1:
                res_acts = res_skip_acts[:, : self.hidden_channels, :]
                x = x + res_acts
                output = output + res_skip_acts[:, self.hidden_channels :, :]
            else:
                output = output + res_skip_acts
        return output

    def remove_weight_norm(self):
        if self.gin_channels != 0:
            remove_weight_norm(self.cond_layer)
        for layer in self.in_layers:
            remove_weight_norm(layer)
        for layer in self.res_skip_layers:
            remove_weight_norm(layer)


class FlipGather(nn.Module):
    """Нативный для DirectML разворот каналов через Gather(axis=1) вместо Slice(step=-1)."""

    def __init__(self, channels: int):
        super().__init__()
        self.register_buffer(
            "flip_idx",
            torch.arange(channels - 1, -1, -1, dtype=torch.long),
            persistent=False,
        )

    def forward(self, x: torch.Tensor, g: Optional[torch.Tensor] = None) -> torch.Tensor:
        return torch.index_select(x, 1, self.flip_idx)


class ResidualCouplingLayer(nn.Module):
    def __init__(
        self,
        channels: int,
        hidden_channels: int,
        kernel_size: int,
        dilation_rate: int,
        n_layers: int,
        p_dropout: float = 0.0,
        gin_channels: int = 0,
    ):
        super().__init__()
        self.half_channels = channels // 2
        self.pre = nn.Conv1d(self.half_channels, hidden_channels, 1)
        self.enc = WN(
            hidden_channels,
            kernel_size,
            dilation_rate,
            n_layers,
            p_dropout=p_dropout,
            gin_channels=gin_channels,
        )
        self.post = nn.Conv1d(hidden_channels, self.half_channels, 1)

    def forward(self, x: torch.Tensor, g: Optional[torch.Tensor] = None) -> torch.Tensor:
        x0, x1 = torch.split(x, [self.half_channels, self.half_channels], dim=1)
        h = self.pre(x0)
        h = self.enc(h, g=g)
        m = self.post(h)
        x1 = x1 - m
        return torch.cat([x0, x1], dim=1)

    def remove_weight_norm(self):
        self.enc.remove_weight_norm()


class ResidualCouplingBlock(nn.Module):
    def __init__(
        self,
        channels: int,
        hidden_channels: int,
        kernel_size: int,
        dilation_rate: int,
        n_layers: int,
        n_flows: int = 4,
        gin_channels: int = 0,
    ):
        super().__init__()
        self.flows = nn.ModuleList()
        for _ in range(n_flows):
            self.flows.append(
                ResidualCouplingLayer(
                    channels,
                    hidden_channels,
                    kernel_size,
                    dilation_rate,
                    n_layers,
                    gin_channels=gin_channels,
                )
            )
            self.flows.append(FlipGather(channels))

    def forward(self, x: torch.Tensor, g: Optional[torch.Tensor] = None) -> torch.Tensor:
        for flow in reversed(self.flows):
            x = flow(x, g=g)
        return x

    def remove_weight_norm(self):
        for i in range(0, len(self.flows), 2):
            self.flows[i].remove_weight_norm()


class ResBlock1(nn.Module):
    def __init__(self, channels: int, kernel_size: int = 3, dilation: Tuple[int, ...] = (1, 3, 5)):
        super().__init__()
        self.convs1 = nn.ModuleList(
            [
                weight_norm(
                    Conv1d(
                        channels,
                        channels,
                        kernel_size,
                        1,
                        dilation=d,
                        padding=get_padding(kernel_size, d),
                    )
                )
                for d in dilation
            ]
        )
        self.convs2 = nn.ModuleList(
            [
                weight_norm(
                    Conv1d(
                        channels,
                        channels,
                        kernel_size,
                        1,
                        dilation=1,
                        padding=get_padding(kernel_size, 1),
                    )
                )
                for _ in dilation
            ]
        )

    def forward(self, x: torch.Tensor) -> torch.Tensor:
        for c1, c2 in zip(self.convs1, self.convs2):
            xt = F.leaky_relu(x, LRELU_SLOPE)
            xt = c1(xt)
            xt = F.leaky_relu(xt, LRELU_SLOPE)
            xt = c2(xt)
            x = xt + x
        return x

    def remove_weight_norm(self):
        for layer in self.convs1:
            remove_weight_norm(layer)
        for layer in self.convs2:
            remove_weight_norm(layer)


class ResBlock2(nn.Module):
    def __init__(self, channels: int, kernel_size: int = 3, dilation: Tuple[int, ...] = (1, 3)):
        super().__init__()
        self.convs = nn.ModuleList(
            [
                weight_norm(
                    Conv1d(
                        channels,
                        channels,
                        kernel_size,
                        1,
                        dilation=d,
                        padding=get_padding(kernel_size, d),
                    )
                )
                for d in dilation
            ]
        )

    def forward(self, x: torch.Tensor) -> torch.Tensor:
        for c in self.convs:
            xt = F.leaky_relu(x, LRELU_SLOPE)
            xt = c(xt)
            x = xt + x
        return x

    def remove_weight_norm(self):
        for layer in self.convs:
            remove_weight_norm(layer)


class SourceModuleExternalHar(nn.Module):
    """Принимает готовый тензор `har` `[B, T*hop, 1]` (вычисленный в Rust без RandomNormalLike/CumSum)."""

    def __init__(self, harmonic_num: int = 0):
        super().__init__()
        self.l_linear = nn.Linear(harmonic_num + 1, 1)
        self.l_tanh = nn.Tanh()

    def forward(self, har: torch.Tensor) -> torch.Tensor:
        return self.l_tanh(self.l_linear(har))


class GeneratorNSF(nn.Module):
    def __init__(
        self,
        initial_channel: int,
        resblock: str,
        resblock_kernel_sizes: List[int],
        resblock_dilation_sizes: List[List[int]],
        upsample_rates: List[int],
        upsample_initial_channel: int,
        upsample_kernel_sizes: List[int],
        gin_channels: int,
        sr: int,
        conv_post_bias: bool = False,
    ):
        super().__init__()
        self.num_kernels = len(resblock_kernel_sizes)
        self.num_upsamples = len(upsample_rates)
        self.upp = int(math.prod(upsample_rates))
        self.m_source = SourceModuleExternalHar(harmonic_num=0)

        self.conv_pre = Conv1d(initial_channel, upsample_initial_channel, 7, 1, padding=3)
        resblock_cls = ResBlock1 if str(resblock) == "1" else ResBlock2

        self.ups = nn.ModuleList()
        self.noise_convs = nn.ModuleList()
        for i, (u, k) in enumerate(zip(upsample_rates, upsample_kernel_sizes)):
            c_cur = upsample_initial_channel // (2 ** (i + 1))
            self.ups.append(
                weight_norm(
                    ConvTranspose1d(
                        upsample_initial_channel // (2 ** i),
                        c_cur,
                        k,
                        u,
                        padding=(k - u) // 2,
                    )
                )
            )
            if i + 1 < len(upsample_rates):
                stride_f0 = int(math.prod(upsample_rates[i + 1 :]))
                self.noise_convs.append(
                    Conv1d(
                        1,
                        c_cur,
                        kernel_size=stride_f0 * 2,
                        stride=stride_f0,
                        padding=stride_f0 // 2,
                    )
                )
            else:
                self.noise_convs.append(Conv1d(1, c_cur, kernel_size=1))

        self.resblocks = nn.ModuleList()
        ch = upsample_initial_channel
        for i in range(len(self.ups)):
            ch = upsample_initial_channel // (2 ** (i + 1))
            for k, d in zip(resblock_kernel_sizes, resblock_dilation_sizes):
                self.resblocks.append(resblock_cls(ch, k, tuple(d)))

        self.conv_post = Conv1d(ch, 1, 7, 1, padding=3, bias=conv_post_bias)
        if gin_channels != 0:
            self.cond = nn.Conv1d(gin_channels, upsample_initial_channel, 1)
        else:
            self.cond = None

    def forward(
        self, x: torch.Tensor, har: torch.Tensor, g: Optional[torch.Tensor] = None
    ) -> torch.Tensor:
        har_source = self.m_source(har).transpose(1, 2)

        x = self.conv_pre(x)
        if g is not None and self.cond is not None:
            x = x + self.cond(g)

        for i in range(self.num_upsamples):
            x = F.leaky_relu(x, LRELU_SLOPE)
            x = self.ups[i](x)
            x = x + self.noise_convs[i](har_source)
            xs = None
            for j in range(self.num_kernels):
                rb_out = self.resblocks[i * self.num_kernels + j](x)
                xs = rb_out if xs is None else (xs + rb_out)
            x = xs / self.num_kernels

        x = F.leaky_relu(x)
        x = self.conv_post(x)
        return torch.tanh(x)

    def remove_weight_norm(self):
        for layer in self.ups:
            remove_weight_norm(layer)
        for block in self.resblocks:
            block.remove_weight_norm()


class GeneratorNoF0(nn.Module):
    def __init__(
        self,
        initial_channel: int,
        resblock: str,
        resblock_kernel_sizes: List[int],
        resblock_dilation_sizes: List[List[int]],
        upsample_rates: List[int],
        upsample_initial_channel: int,
        upsample_kernel_sizes: List[int],
        gin_channels: int,
        conv_post_bias: bool = False,
    ):
        super().__init__()
        self.num_kernels = len(resblock_kernel_sizes)
        self.num_upsamples = len(upsample_rates)
        self.upp = int(math.prod(upsample_rates))
        self.conv_pre = Conv1d(initial_channel, upsample_initial_channel, 7, 1, padding=3)
        resblock_cls = ResBlock1 if str(resblock) == "1" else ResBlock2

        self.ups = nn.ModuleList()
        for i, (u, k) in enumerate(zip(upsample_rates, upsample_kernel_sizes)):
            self.ups.append(
                weight_norm(
                    ConvTranspose1d(
                        upsample_initial_channel // (2 ** i),
                        upsample_initial_channel // (2 ** (i + 1)),
                        k,
                        u,
                        padding=(k - u) // 2,
                    )
                )
            )

        self.resblocks = nn.ModuleList()
        ch = upsample_initial_channel
        for i in range(len(self.ups)):
            ch = upsample_initial_channel // (2 ** (i + 1))
            for k, d in zip(resblock_kernel_sizes, resblock_dilation_sizes):
                self.resblocks.append(resblock_cls(ch, k, tuple(d)))

        self.conv_post = Conv1d(ch, 1, 7, 1, padding=3, bias=conv_post_bias)
        if gin_channels != 0:
            self.cond = nn.Conv1d(gin_channels, upsample_initial_channel, 1)
        else:
            self.cond = None

    def forward(self, x: torch.Tensor, g: Optional[torch.Tensor] = None) -> torch.Tensor:
        x = self.conv_pre(x)
        if g is not None and self.cond is not None:
            x = x + self.cond(g)

        for i in range(self.num_upsamples):
            x = F.leaky_relu(x, LRELU_SLOPE)
            x = self.ups[i](x)
            xs = None
            for j in range(self.num_kernels):
                rb_out = self.resblocks[i * self.num_kernels + j](x)
                xs = rb_out if xs is None else (xs + rb_out)
            x = xs / self.num_kernels

        x = F.leaky_relu(x)
        x = self.conv_post(x)
        return torch.tanh(x)

    def remove_weight_norm(self):
        for layer in self.ups:
            remove_weight_norm(layer)
        for block in self.resblocks:
            block.remove_weight_norm()


class RvcSynthesizerOnnx(nn.Module):
    def __init__(
        self,
        phone_dim: int,
        inter_channels: int,
        hidden_channels: int,
        filter_channels: int,
        n_heads: int,
        n_layers: int,
        kernel_size: int,
        p_dropout: float,
        resblock: str,
        resblock_kernel_sizes: List[int],
        resblock_dilation_sizes: List[List[int]],
        upsample_rates: List[int],
        upsample_initial_channel: int,
        upsample_kernel_sizes: List[int],
        spk_embed_dim: int,
        gin_channels: int,
        sr: int,
        has_f0: bool = True,
        conv_post_bias: bool = False,
    ):
        super().__init__()
        self.has_f0 = has_f0
        self.phone_dim = phone_dim
        self.inter_channels = inter_channels
        self.sr = sr
        self.hop_length = int(math.prod(upsample_rates))

        self.enc_p = TextEncoder(
            phone_dim,
            inter_channels,
            hidden_channels,
            filter_channels,
            n_heads,
            n_layers,
            kernel_size,
            p_dropout,
            f0=has_f0,
        )
        self.flow = ResidualCouplingBlock(
            inter_channels,
            hidden_channels,
            5,
            1,
            3,
            gin_channels=gin_channels,
        )
        self.emb_g = nn.Embedding(spk_embed_dim, gin_channels)

        if has_f0:
            self.dec = GeneratorNSF(
                inter_channels,
                resblock,
                resblock_kernel_sizes,
                resblock_dilation_sizes,
                upsample_rates,
                upsample_initial_channel,
                upsample_kernel_sizes,
                gin_channels=gin_channels,
                sr=sr,
                conv_post_bias=conv_post_bias,
            )
        else:
            self.dec = GeneratorNoF0(
                inter_channels,
                resblock,
                resblock_kernel_sizes,
                resblock_dilation_sizes,
                upsample_rates,
                upsample_initial_channel,
                upsample_kernel_sizes,
                gin_channels=gin_channels,
                conv_post_bias=conv_post_bias,
            )

    def remove_weight_norm(self):
        self.dec.remove_weight_norm()
        self.flow.remove_weight_norm()

    def forward_f0(
        self,
        phone: torch.Tensor,
        pitch: torch.Tensor,
        har: torch.Tensor,
        ds: torch.Tensor,
        rnd: torch.Tensor,
    ) -> torch.Tensor:
        g = self.emb_g(ds).unsqueeze(-1)
        m_p, logs_p = self.enc_p(phone, pitch)
        z_p = m_p + torch.exp(logs_p) * rnd * 0.66666
        z = self.flow(z_p, g=g)
        return self.dec(z, har, g=g)

    def forward_no_f0(
        self,
        phone: torch.Tensor,
        ds: torch.Tensor,
        rnd: torch.Tensor,
    ) -> torch.Tensor:
        g = self.emb_g(ds).unsqueeze(-1)
        m_p, logs_p = self.enc_p(phone, None)
        z_p = m_p + torch.exp(logs_p) * rnd * 0.66666
        z = self.flow(z_p, g=g)
        return self.dec(z, g=g)

    def forward(self, *args):
        if self.has_f0:
            return self.forward_f0(*args)
        return self.forward_no_f0(*args)

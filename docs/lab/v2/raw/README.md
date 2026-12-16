# 原始测量记录

每份压缩包只收录数值轨迹、实验场景与构建元数据。不包含密钥、证书、进程配置或应用日志。按同一主机时基离线复算，不能用来判断跨机器时钟精度。

| 压缩包 | 构建 | 内容 |
|---|---|---|
| [full.zip](full.zip) | d8ef787 | 最终版 18 个场景，各 3 个种子 |
| [extra.zip](extra.zip) | d8ef787 | 基线、3 Mbps 和独立丢包 1% 各补 7 个种子 |
| [before.zip](before.zip) | 9d21fff | 旧版固定运动相机回放，9 轮 |
| [after.zip](after.zip) | d8ef787 | 最终版同种子固定运动相机回放，9 轮 |
| [prior-full.zip](prior-full.zip) | 5ca4bec | 增加关键帧保护前的全矩阵 54 轮 |
| [prior-extra.zip](prior-extra.zip) | 5ca4bec | 增加关键帧保护前的扩展 21 轮，含 808 号种子 |
| [prior-after.zip](prior-after.zip) | 5ca4bec | 增加关键帧保护前的固定运动回放 9 轮 |
| [burst-full.zip](burst-full.zip) | 6a35f4c | 加入关键帧峰值限制前的全矩阵 54 轮 |
| [burst-extra.zip](burst-extra.zip) | 6a35f4c | 峰值限制前的扩展 21 轮，含 3 Mbps 下 606 号种子 |
| [burst-after.zip](burst-after.zip) | 6a35f4c | 峰值限制前的固定运动回放 9 轮 |
| [smooth-full.zip](smooth-full.zip) | 8a21c48 | 检查遥测回执进展前的 54 轮，含 202 号种子超时制动 |
| [smooth-extra.zip](smooth-extra.zip) | 8a21c48 | 检查回执进展前的扩展 21 轮 |
| [smooth-after.zip](smooth-after.zip) | 8a21c48 | 检查回执进展前的固定运动回放 9 轮 |
| [transition-extra.zip](transition-extra.zip) | 3015bf4 | 加强 IDR 保护后的 21 轮，含 3 Mbps 下的迟到分片 |
| [first.zip](first.zip) | 266b986 | 修正前全矩阵 54 轮 |
| [first-extra.zip](first-extra.zip) | d56546f | 首次扩展 21 轮 |
| [experiments.zip](experiments.zip) | 32b6a6a、552234c | 分组对照 24 轮，各组下有独立的 traces 目录 |

[最终逐轮结果](../review.html) · [关键帧纠错调整前](../prior-review.html) · [峰值限制前](../burst-review.html) · [回执检查前](../smooth-review.html)

## 复算

在仓库根目录运行以下命令。Linux、Python 3.11 以上版本即可，复算不启动三端，也不需要 Rust 工具链或测试证书。选择新的工作目录，避免解压覆盖已有文件。

~~~bash
raw=docs/lab/v2/raw
(cd "$raw" && sha256sum --check SHA256SUMS)
mkdir -p logs/recalculate
for group in full extra before after prior-full prior-extra prior-after burst-full burst-extra burst-after smooth-full smooth-extra smooth-after transition-extra first first-extra experiments; do
  python3 -m zipfile -e "$raw/$group.zip" "logs/recalculate/$group"
done
python3 -B scripts/lab_audit.py logs/recalculate/full/traces logs/recalculate/extra/traces \
  --motion logs/recalculate/before/traces logs/recalculate/after/traces \
  --complete --out logs/recalculate/final
python3 -B scripts/lab_report.py logs/recalculate/full/traces --out logs/recalculate/matrix
~~~

验收未通过时脚本保留结果并返回 1。复算早期失败和某个纠错对照组可分别执行以下命令。首次验收预期报告 8 轮问题，第二次验收预期报告 1 轮问题，过渡版扩展测试有 2 轮问题，峰值限制前的验收有 1 轮问题，加入遥测回执进展检查前有 1 轮问题。

~~~bash
python3 -B scripts/lab_audit.py logs/recalculate/first/traces logs/recalculate/first-extra/traces \
  --out logs/recalculate/first-review
python3 -B scripts/lab_audit.py logs/recalculate/prior-full/traces logs/recalculate/prior-extra/traces \
  --motion logs/recalculate/before/traces logs/recalculate/prior-after/traces \
  --complete --out logs/recalculate/prior-review
python3 -B scripts/lab_audit.py logs/recalculate/transition-extra/traces --out logs/recalculate/transition-review
python3 -B scripts/lab_audit.py logs/recalculate/burst-full/traces logs/recalculate/burst-extra/traces \
  --motion logs/recalculate/before/traces logs/recalculate/burst-after/traces \
  --complete --out logs/recalculate/burst-review
python3 -B scripts/lab_audit.py logs/recalculate/smooth-full/traces logs/recalculate/smooth-extra/traces \
  --motion logs/recalculate/before/traces logs/recalculate/smooth-after/traces \
  --complete --out logs/recalculate/smooth-review
python3 -B scripts/lab_report.py logs/recalculate/experiments/stage-reference/traces \
  --out logs/recalculate/reference
~~~

环境信息记录在每批次的 `environment.json`。复算依赖采样文件本身。相同种子不能保证实时时序、包序列和逐轮数值完全相同。

## 字段说明

- 本次构建在 `vehicle.csv` 增加了 `progress_ms`，记录车端上次在有效指令中收到更新遥测标记后经过的时间。驾驶态下该值达到 250 ms 记作超时。历史版本没有此列，复算历史结果沿用原保护检查。
- 汇总表中的 `max_parity` 来自车端采样中的档位纠错值。自 `3015bf4` 起，主路 4 档 IDR 额外使用 2 片冗余。实际单帧冗余数以 `vehicle-events.csv` 的 `encoded` 行 `parity` 为准。`pipeline.csv` 中的校验字节数按实际单帧值计算。
- `checks.csv` 的 `slow_link` 和 `slow_observer` 是同一次慢速旁观测试的两个窗口。前者属于旁观端，后者属于驾驶端。两者的末态字段都来自模拟车辆，不能据此判断各自是否有驾驶权。
- 图表中的制动时刻来自车端物理采样。归档只用于同机离线对齐。数值可重算到小数点后三位，测量本身不具备微秒级的端到端精度。

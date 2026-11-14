# SPDX-License-Identifier: Apache-2.0
"""wident — 应用负载识别原型（Kleinia 生态）。

只做识别，不做切换：快照 → 特征提取 → 分组 → 闭集规则 → 决策记录；
无规则命中即弃权（unknown，映射默认策略），本库绝不执行任何切换动作。
"""
__version__ = "0.1.0"

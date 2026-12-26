# 原生任务与会话拦截

IDA 的只读字符串区列出 111 个规范 task:: 名和 140 个任务相关 RTTI 类型。类型包含嵌套类，数量不能相加。SCRIPT 的 _task 有 67 个名字，全部能在 PE 匹配。64 个 ID 有 2,231 个直接调用点，入口图有 63 个 ID 的 1,967 处。

## 分派证据

1. [build_task_registry](../../Source/Families/shinki-emu-luca/src/session.rs#L3808) 从包表构造注册表。[register_engine_tasks](../../Source/Families/shinki-emu-luca/src/task.rs#L570) 只接受 BootLogo、TitleMenu、MessageWin、SelectWin、MessageLog（含 BackLog 别名）、LogVoice。与 67 个表名相交为零。即使其他包命中，在这里登记的是按 tick 完成的 TimedTask，不能据此确认原生行为。
2. [poll_host_task](../../Source/Families/shinki-emu-luca/src/session.rs#L3865) 先截获 T003 和 T025。T003 收到 152 条日期请求，但 [draw](../../Source/Families/shinki-emu-luca/src/ui/date_eye_catch.rs#L226) 在无模型时直接返回 false。T025 要在档位前置条件成立后才有意义。A0 默认无可选项，A1 针对本 PE 写入两个选项和变量绑定，条件、动画和取消仍待证。
3. 其余默认进入 [dispatch_new](../../Source/Families/shinki-emu-luca/src/task.rs#L733) 的 Ignored 分支。[poll_vm](../../Source/Families/shinki-emu-luca/src/task.rs#L694) 调用 [finish_pending_task](../../Source/Families/shinki-emu-luca/src/vm/exec.rs#L343) 并传 None。PC 前进，原变量不变。有自定义兼容配置才可指定结果，缺失注册表或出错时会话另有 Some(0) 路径。这三种情况必须分开。
4. 因此默认路径有 62 种任务、2,078 个调用点没有对应处理器，保守入口图内为 61 个 ID、1,815 个点。把无数据的日期拦截加上，全包 2,230 个点仍不能提供相应任务效果。剩下一处也只标部分。这个数字与全部游戏功能的完成率没有换算关系。

## 任务族

| 类别 | 表项 | 使用 | 全包 | 入口 | 待复核行为 |
|---|---|---|---|---|---|
| 调试 | 1 | 1 | 39 | 0 | 独立入口，调试 UI 与选择返回值未对应 |
| 清场 | 1 | 1 | 53 | 53 | 时长与通道、图层、音频的清理顺序未知 |
| 日期 | 2 | 2 | 160 | 159 | 日期键、背景、遮罩、时间轴、可跳过条件 |
| 地图 | 2 | 1 | 27 | 27 | 选择结果写回、当日门控、点击与取消 |
| 捕获与对战 | 8 | 8 | 41 | 21 | 投饵、牌组、排名、捕获、战斗与持久状态 |
| 获得与记录 | 2 | 2 | 542 | 342 | 记录写入、字串替换、已获得去重和展示时序 |
| 交互对话框 | 3 | 3 | 3 | 3 | 模态输入、语言、结果变量及前置条件 |
| 球赛 | 7 | 7 | 23 | 23 | 搭档、赛程、输入、计分、分支和清理 |
| 商店与选择 | 2 | 2 | 2 | 2 | 候选项、选择限制、取消及回写 |
| 场景专用任务 | 3 | 3 | 27 | 23 | 原生状态机、持续时间、重入与退出未定 |
| 粒子与特效 | 23 | 22 | 1148 | 1148 | 开始、更新、终止、颜色与层混合 |
| 移动 | 4 | 4 | 37 | 37 | 滚动、循环、位移和结束标志 |
| 文字演出 | 5 | 4 | 125 | 125 | 语言、字形、时间与遮挡关系 |
| 职员表 | 4 | 4 | 4 | 4 | 动画、音频同步、跳过与结局回调 |

U 为 Unknown，语义或适用性未知。A 为 Analyzed，静态证据已能界定操作，运行路径缺失。P 为 Partial，已有部分逻辑。I 为 Implemented，列明的局部操作已实现，原版等价仍待证明。F 为 Failed，已找到静态反例。V 为 Passed，需有完整的原版行为证据。本审计没有 V。

| 范围 | N | U | A | P | I | F | V |
|---|---|---|---|---|---|---|---|
| A0 已出现任务 | 64 | 60 | 2 | 0 | 0 | 2 | 0 |
| A1 已出现任务 | 64 | 60 | 2 | 1 | 0 | 1 | 0 |
| A1 实际操作数布局 | 191 | 177 | 7 | 1 | 0 | 6 | 0 |

## 逐任务

组别只描述初步审计范围。T009、T053 的结果用途有脚本比较支撑。T055 带一个看似变量编号的字，但未能在条件中找到对应读点，其余任务的首个参数不应一律解释成返回变量。T004、T021、T042 是表中未直接出现的三个任务。

| ID | 名称 | PE地址 | 分类 | 全包 | 入口 | flag | 首个定位 | A0 | A1 | 处理结果 |
|---|---|---|---|---|---|---|---|---|---|---|
| T001 | DebugSelect | 0x140755768 | 调试 | 39 | 0 | 1 | S1 + 0x18 | U | U | 跳过，未见本任务的行为处理器 |
| T002 | AllOut | 0x14074aa08 | 清场 | 53 | 53 | 0/1 | S17 + 0x669a | U | U | 跳过，未见本任务的行为处理器 |
| T003 | DateEyeCatch | 0x140755790 | 日期 | 152 | 151 | 0 | S1 + 0x7ccc | F | F | 会话拦截，但 A0 默认和 A1 内置数据均无日期模型 |
| T004 | MapSelect | 0x140755780 | 地图 | 0 | 0 | — | — | U | U | 表内未调用 |
| T005 | ShimakingSetFeed | 0x1407557c0 | 捕获与对战 | 26 | 6 | 3 | S1 + 0x28f2 | U | U | 跳过，未见本任务的行为处理器 |
| T006 | ShimakingCapture | 0x1407557a8 | 捕获与对战 | 7 | 7 | 1 | S2 + 0x492 | U | U | 跳过，未见本任务的行为处理器 |
| T007 | ShimakingSelect | 0x1407557f8 | 捕获与对战 | 1 | 1 | 1 | S2 + 0xc88 | U | U | 跳过，未见本任务的行为处理器 |
| T008 | TitleShowAnime | 0x1407558e8 | 获得与记录 | 181 | 181 | 0/1/3 | S2 + 0x104b6 | U | U | 跳过，未见本任务的行为处理器 |
| T009 | GraphicDialog | 0x140755930 | 交互对话框 | 1 | 1 | 1 | S11 + 0x2979e | A | A | 跳过，后续比较依赖选择结果 |
| T010 | TableTennis | 0x140755918 | 球赛 | 1 | 1 | 3 | S3 + 0x18 | U | U | 跳过，未见本任务的行为处理器 |
| T011 | DagashiSelect | 0x140755960 | 商店与选择 | 1 | 1 | 3 | S5 + 0x18 | U | U | 跳过，未见本任务的行为处理器 |
| T012 | ShimakingVSScreen | 0x1407558d0 | 捕获与对战 | 1 | 1 | 1 | S2 + 0xcce | U | U | 跳过，未见本任务的行为处理器 |
| T013 | ShimakingFight | 0x1407558b8 | 捕获与对战 | 1 | 1 | 3 | S2 + 0x1086 | U | U | 跳过，未见本任务的行为处理器 |
| T014 | ShimakingSelectDeck | 0x1407557d8 | 捕获与对战 | 2 | 2 | 3 | S2 + 0xd5a | U | U | 跳过，未见本任务的行为处理器 |
| T015 | ShimakingRanking | 0x140755810 | 捕获与对战 | 1 | 1 | 1 | S278 + 0xe3fe | U | U | 跳过，未见本任务的行为处理器 |
| T016 | Mayohiga | 0x140755a10 | 场景专用任务 | 17 | 13 | 1/3 | S1 + 0x13794 | U | U | 跳过，未见本任务的行为处理器 |
| T017 | EfButterflyKM0817 | 0x140755948 | 粒子与特效 | 3 | 3 | 1 | S159 + 0x20b82 | U | U | 跳过，未见本任务的行为处理器 |
| T018 | EfButterflyKM0819 | 0x140755990 | 粒子与特效 | 3 | 3 | 1 | S165 + 0x9f48 | U | U | 跳过，未见本任务的行为处理器 |
| T019 | EfButterflySR0821 | 0x140755978 | 粒子与特效 | 5 | 5 | 1 | S90 + 0x2ca2 | U | U | 跳过，未见本任务的行为处理器 |
| T020 | EfButterflyLine01 | 0x1407559b8 | 粒子与特效 | 2 | 2 | 1 | S244 + 0x9ffc | U | U | 跳过，未见本任务的行为处理器 |
| T021 | EfButterflyUM0803 | 0x1407559d0 | 粒子与特效 | 0 | 0 | — | — | U | U | 表内未调用 |
| T022 | BGPanLoop | 0x1407559a8 | 移动 | 29 | 29 | 1 | S135 + 0x5334 | U | U | 跳过，未见本任务的行为处理器 |
| T023 | BGPanLoop2 | 0x1407559e8 | 移动 | 4 | 4 | 1 | S135 + 0x5dc6 | U | U | 跳过，未见本任务的行为处理器 |
| T024 | GetRecord | 0x140755a00 | 获得与记录 | 361 | 161 | 1 | S1 + 0x15f7c | U | U | 跳过，未见本任务的行为处理器 |
| T025 | PrologueDialog | 0x140755a40 | 交互对话框 | 1 | 1 | 3 | S6 + 0x13a | F | P | A0 默认按钮为空，A1 有按钮和结果变量绑定 |
| T026 | EfButterflySR0821_10 | 0x140755a20 | 粒子与特效 | 12 | 12 | 1 | S90 + 0x12dae | U | U | 跳过，未见本任务的行为处理器 |
| T027 | EfThrob | 0x140755a70 | 粒子与特效 | 5 | 5 | 1 | S76 + 0x2ec0 | U | U | 跳过，未见本任务的行为处理器 |
| T028 | EfButterfly | 0x140755a58 | 粒子与特效 | 186 | 186 | 1 | S105 + 0xe3fc | U | U | 跳过，未见本任务的行为处理器 |
| T029 | EfButterfly2 | 0x140755a98 | 粒子与特效 | 109 | 109 | 0/1 | S105 + 0xe6f2 | U | U | 跳过，未见本任务的行为处理器 |
| T030 | EfButterflyCmb3 | 0x140755a80 | 粒子与特效 | 107 | 107 | 0/1 | S105 + 0xe6fa | U | U | 跳过，未见本任务的行为处理器 |
| T031 | EfButterflyCmb4 | 0x140755ac8 | 粒子与特效 | 113 | 113 | 0/1 | S105 + 0xe702 | U | U | 跳过，未见本任务的行为处理器 |
| T032 | EfButterflyCmb10 | 0x140755ab0 | 粒子与特效 | 108 | 108 | 0/1 | S105 + 0xe70a | U | U | 跳过，未见本任务的行为处理器 |
| T033 | EfLightBall | 0x140755af8 | 粒子与特效 | 11 | 11 | 1 | S105 + 0xe136 | U | U | 跳过，未见本任务的行为处理器 |
| T034 | EfLightBall2 | 0x140755ae0 | 粒子与特效 | 7 | 7 | 0/1 | S105 + 0xe38e | U | U | 跳过，未见本任务的行为处理器 |
| T035 | EfButterflyRel | 0x140755b28 | 粒子与特效 | 108 | 108 | 0/1 | S105 + 0xe712 | U | U | 跳过，未见本任务的行为处理器 |
| T036 | EfButterflyAI | 0x140755b10 | 粒子与特效 | 105 | 105 | 0/1 | S105 + 0xe71a | U | U | 跳过，未见本任务的行为处理器 |
| T037 | EfDizzy | 0x140755b58 | 粒子与特效 | 32 | 32 | 1 | S76 + 0x2f40 | U | U | 跳过，未见本任务的行为处理器 |
| T038 | EfClimbTrees | 0x140755b40 | 粒子与特效 | 5 | 5 | 1 | S145 + 0x7a6c | U | U | 跳过，未见本任务的行为处理器 |
| T039 | FontEffect | 0x140755b80 | 文字演出 | 29 | 29 | 0/1 | S110 + 0x7256 | U | U | 跳过，未见本任务的行为处理器 |
| T040 | AOFontEffect | 0x140755b68 | 文字演出 | 18 | 18 | 0/1 | S135 + 0x1398c | U | U | 跳过，未见本任务的行为处理器 |
| T041 | AOEndFontEffect | 0x140755bb0 | 文字演出 | 48 | 48 | 0 | S135 + 0x1ad92 | U | U | 跳过，未见本任务的行为处理器 |
| T042 | PocketFontEffect | 0x140755b98 | 文字演出 | 0 | 0 | — | — | U | U | 表内未调用 |
| T043 | TableTennisCutin | 0x140755be0 | 球赛 | 10 | 10 | 0/1 | S63 + 0x5588 | U | U | 跳过，未见本任务的行为处理器 |
| T044 | MayoigaLight | 0x140755bc8 | 场景专用任务 | 8 | 8 | 1 | S234 + 0x26c22 | U | U | 跳过，未见本任务的行为处理器 |
| T045 | ShimamonCard | 0x140755c08 | 捕获与对战 | 2 | 2 | 1 | S278 + 0x17e9a | U | U | 跳过，未见本任务的行为处理器 |
| T046 | CGBure | 0x140755bf8 | 粒子与特效 | 5 | 5 | 1 | S279 + 0x1d426 | U | U | 跳过，未见本任务的行为处理器 |
| T047 | StaffRoll2 | 0x140755c38 | 职员表 | 1 | 1 | 3 | S245 + 0x19bb8 | U | U | 跳过，未见本任务的行为处理器 |
| T048 | StaffRoll3 | 0x140755c20 | 职员表 | 1 | 1 | 3 | S234 + 0x28128 | U | U | 跳过，未见本任务的行为处理器 |
| T049 | StaffRoll4 | 0x140755c60 | 职员表 | 1 | 1 | 3 | S279 + 0x20cd8 | U | U | 跳过，未见本任务的行为处理器 |
| T050 | SCFlash | 0x140755c50 | 粒子与特效 | 182 | 182 | 0/1 | S2 + 0x4d38 | U | U | 跳过，未见本任务的行为处理器 |
| T051 | UmiDialog | 0x140755c90 | 交互对话框 | 1 | 1 | 3 | S6 + 0x128 | U | U | 跳过，未见本任务的行为处理器 |
| T052 | RenderShake | 0x140755c78 | 粒子与特效 | 20 | 20 | 1 | S2 + 0x15f4 | U | U | 跳过，未见本任务的行为处理器 |
| T053 | MapSelectRB | 0x140755cb8 | 地图 | 27 | 27 | 1 | S281 + 0x76 | A | A | 跳过，后续比较依赖选择结果 |
| T054 | DateEyeCatchMK | 0x140755ca0 | 日期 | 8 | 8 | 1 | S291 + 0x18 | U | U | 跳过，未见本任务的行为处理器 |
| T055 | ShimaponSelect | 0x140755cf0 | 商店与选择 | 1 | 1 | 1 | S415 + 0x76 | U | U | 跳过，未见本任务的行为处理器 |
| T056 | RBTennisPartnerSelect | 0x140755cd0 | 球赛 | 1 | 1 | 1 | S415 + 0x3a8 | U | U | 跳过，未见本任务的行为处理器 |
| T057 | RBTennisTournament | 0x140755d28 | 球赛 | 3 | 3 | 3 | S414 + 0x5d12 | U | U | 跳过，未见本任务的行为处理器 |
| T058 | RB_mng_table_tennis_flow | 0x140755d08 | 球赛 | 3 | 3 | 1 | S414 + 0xf742 | U | U | 跳过，未见本任务的行为处理器 |
| T059 | RBTennisFreeMatch | 0x140755d60 | 球赛 | 1 | 1 | 1 | S415 + 0x22 | U | U | 跳过，未见本任务的行为处理器 |
| T060 | StaffRollRBTennis | 0x140755d48 | 职员表 | 1 | 1 | 3 | S415 + 0x127c | U | U | 跳过，未见本任务的行为处理器 |
| T061 | TableTennisCutinRB | 0x140755d90 | 球赛 | 4 | 4 | 1 | S284 + 0x6b2a | U | U | 跳过，未见本任务的行为处理器 |
| T062 | PataPataRB | 0x140755d78 | 场景专用任务 | 2 | 2 | 0/1 | S295 + 0x58ae | U | U | 跳过，未见本任务的行为处理器 |
| T063 | BGPanLoopEX | 0x140755dc8 | 移动 | 2 | 2 | 1 | S406 + 0x1a4 | U | U | 跳过，未见本任务的行为处理器 |
| T064 | EfButterfly3 | 0x140755db0 | 粒子与特效 | 2 | 2 | 1 | S406 + 0x1d8 | U | U | 跳过，未见本任务的行为处理器 |
| T065 | BGMove | 0x140755df0 | 移动 | 2 | 2 | 1 | S244 + 0xa110 | U | U | 跳过，未见本任务的行为处理器 |
| T066 | EFFNoise | 0x140755de0 | 粒子与特效 | 18 | 18 | 0 | S110 + 0x71a6 | U | U | 跳过，未见本任务的行为处理器 |
| T067 | EFJimaku | 0x140755e00 | 文字演出 | 30 | 30 | 1 | S137 + 0x1f24 | U | U | 跳过，未见本任务的行为处理器 |

## 逐操作数布局

长度已去除指令头、flag 前缀和任务 ID，仍保留后续全部参数。可变长文字数据会形成多个宽度，不能据此推出相同数量的原生分支。入口图覆盖 153 组。

| ID | 名称 | flag | 参数字节 | 全包 | 入口 | 首个定位 | A0 | A1 |
|---|---|---|---|---|---|---|---|---|
| T001.1.68 | DebugSelect | 1 | 68 | 1 | 0 | S1 + 0x1209a | U | U |
| T001.1.76 | DebugSelect | 1 | 76 | 1 | 0 | S1 + 0xee04 | U | U |
| T001.1.100 | DebugSelect | 1 | 100 | 1 | 0 | S1 + 0x90d4 | U | U |
| T001.1.120 | DebugSelect | 1 | 120 | 1 | 0 | S1 + 0x3652 | U | U |
| T001.1.130 | DebugSelect | 1 | 130 | 1 | 0 | S1 + 0x15bfe | U | U |
| T001.1.134 | DebugSelect | 1 | 134 | 1 | 0 | S1 + 0x15a6a | U | U |
| T001.1.142 | DebugSelect | 1 | 142 | 1 | 0 | S1 + 0x11ec0 | U | U |
| T001.1.146 | DebugSelect | 1 | 146 | 1 | 0 | S1 + 0xd44 | U | U |
| T001.1.160 | DebugSelect | 1 | 160 | 1 | 0 | S1 + 0x12442 | U | U |
| T001.1.162 | DebugSelect | 1 | 162 | 1 | 0 | S1 + 0x134d4 | U | U |
| T001.1.166 | DebugSelect | 1 | 166 | 1 | 0 | S1 + 0x121c8 | U | U |
| T001.1.176 | DebugSelect | 1 | 176 | 1 | 0 | S1 + 0x10cea | U | U |
| T001.1.188 | DebugSelect | 1 | 188 | 1 | 0 | S1 + 0x18 | U | U |
| T001.1.252 | DebugSelect | 1 | 252 | 1 | 0 | S1 + 0x3852 | U | U |
| T001.1.298 | DebugSelect | 1 | 298 | 1 | 0 | S1 + 0x704a | U | U |
| T001.1.300 | DebugSelect | 1 | 300 | 1 | 0 | S1 + 0x8572 | U | U |
| T001.1.338 | DebugSelect | 1 | 338 | 2 | 0 | S1 + 0x8b10 | U | U |
| T001.1.362 | DebugSelect | 1 | 362 | 1 | 0 | S1 + 0x1267c | U | U |
| T001.1.428 | DebugSelect | 1 | 428 | 1 | 0 | S1 + 0x7df6 | U | U |
| T001.1.432 | DebugSelect | 1 | 432 | 1 | 0 | S1 + 0xef4c | U | U |
| T001.1.440 | DebugSelect | 1 | 440 | 1 | 0 | S1 + 0xd322 | U | U |
| T001.1.520 | DebugSelect | 1 | 520 | 1 | 0 | S1 + 0x5c78 | U | U |
| T001.1.524 | DebugSelect | 1 | 524 | 1 | 0 | S1 + 0x16c66 | U | U |
| T001.1.546 | DebugSelect | 1 | 546 | 1 | 0 | S1 + 0x52aa | U | U |
| T001.1.562 | DebugSelect | 1 | 562 | 1 | 0 | S1 + 0x74ce | U | U |
| T001.1.586 | DebugSelect | 1 | 586 | 1 | 0 | S1 + 0x4842 | U | U |
| T001.1.588 | DebugSelect | 1 | 588 | 1 | 0 | S1 + 0x65fe | U | U |
| T001.1.642 | DebugSelect | 1 | 642 | 1 | 0 | S1 + 0x12bd6 | U | U |
| T001.1.700 | DebugSelect | 1 | 700 | 1 | 0 | S1 + 0x17c0e | U | U |
| T001.1.708 | DebugSelect | 1 | 708 | 1 | 0 | S1 + 0x3a2 | U | U |
| T001.1.720 | DebugSelect | 1 | 720 | 1 | 0 | S1 + 0x3d34 | U | U |
| T001.1.772 | DebugSelect | 1 | 772 | 1 | 0 | S1 + 0x923a | U | U |
| T001.1.834 | DebugSelect | 1 | 834 | 1 | 0 | S1 + 0x9f40 | U | U |
| T001.1.1020 | DebugSelect | 1 | 1020 | 1 | 0 | S1 + 0x10f38 | U | U |
| T001.1.1194 | DebugSelect | 1 | 1194 | 1 | 0 | S1 + 0xf9dc | U | U |
| T001.1.1542 | DebugSelect | 1 | 1542 | 1 | 0 | S1 + 0x1e14 | U | U |
| T001.1.1600 | DebugSelect | 1 | 1600 | 1 | 0 | S1 + 0xd6b2 | U | U |
| T001.1.1944 | DebugSelect | 1 | 1944 | 1 | 0 | S1 + 0x13c4a | U | U |
| T002.0.4 | AllOut | 0 | 4 | 2 | 2 | S205 + 0x328a | U | U |
| T002.0.5 | AllOut | 0 | 5 | 1 | 1 | S244 + 0x1ce66 | U | U |
| T002.1.4 | AllOut | 1 | 4 | 49 | 49 | S17 + 0x669a | U | U |
| T002.1.5 | AllOut | 1 | 5 | 1 | 1 | S176 + 0x2b22 | U | U |
| T003.0.9 | DateEyeCatch | 0 | 9 | 15 | 14 | S1 + 0x7ccc | F | F |
| T003.0.11 | DateEyeCatch | 0 | 11 | 24 | 24 | S6 + 0x3ec2 | F | F |
| T003.0.13 | DateEyeCatch | 0 | 13 | 46 | 46 | S6 + 0x27c6 | F | F |
| T003.0.16 | DateEyeCatch | 0 | 16 | 41 | 41 | S6 + 0x4e40 | F | F |
| T003.0.19 | DateEyeCatch | 0 | 19 | 11 | 11 | S6 + 0x1e48 | F | F |
| T003.0.21 | DateEyeCatch | 0 | 21 | 15 | 15 | S6 + 0x6f24 | F | F |
| T005.3.4 | ShimakingSetFeed | 3 | 4 | 26 | 6 | S1 + 0x28f2 | U | U |
| T006.1.2 | ShimakingCapture | 1 | 2 | 7 | 7 | S2 + 0x492 | U | U |
| T007.1.16 | ShimakingSelect | 1 | 16 | 1 | 1 | S2 + 0xc88 | U | U |
| T008.0.6 | TitleShowAnime | 0 | 6 | 94 | 94 | S11 + 0xe414 | U | U |
| T008.0.56 | TitleShowAnime | 0 | 56 | 14 | 14 | S414 + 0x1fba2 | U | U |
| T008.0.88 | TitleShowAnime | 0 | 88 | 1 | 1 | S278 + 0x17ed0 | U | U |
| T008.0.94 | TitleShowAnime | 0 | 94 | 1 | 1 | S272 + 0x21ec | U | U |
| T008.0.102 | TitleShowAnime | 0 | 102 | 2 | 2 | S96 + 0x4faa | U | U |
| T008.0.104 | TitleShowAnime | 0 | 104 | 1 | 1 | S66 + 0x1364e | U | U |
| T008.0.108 | TitleShowAnime | 0 | 108 | 1 | 1 | S66 + 0x13eb6 | U | U |
| T008.0.114 | TitleShowAnime | 0 | 114 | 1 | 1 | S96 + 0xa782 | U | U |
| T008.0.116 | TitleShowAnime | 0 | 116 | 2 | 2 | S66 + 0x1565a | U | U |
| T008.0.118 | TitleShowAnime | 0 | 118 | 1 | 1 | S66 + 0x12862 | U | U |
| T008.0.124 | TitleShowAnime | 0 | 124 | 3 | 3 | S52 + 0x14e4 | U | U |
| T008.0.126 | TitleShowAnime | 0 | 126 | 1 | 1 | S96 + 0x7374 | U | U |
| T008.0.130 | TitleShowAnime | 0 | 130 | 2 | 2 | S96 + 0x62e0 | U | U |
| T008.0.136 | TitleShowAnime | 0 | 136 | 1 | 1 | S96 + 0x96b8 | U | U |
| T008.0.140 | TitleShowAnime | 0 | 140 | 14 | 14 | S414 + 0x1fc4e | U | U |
| T008.0.144 | TitleShowAnime | 0 | 144 | 1 | 1 | S96 + 0x85c8 | U | U |
| T008.0.152 | TitleShowAnime | 0 | 152 | 1 | 1 | S270 + 0x1f6e | U | U |
| T008.0.178 | TitleShowAnime | 0 | 178 | 1 | 1 | S252 + 0x31e6 | U | U |
| T008.0.182 | TitleShowAnime | 0 | 182 | 14 | 14 | S414 + 0x1fd4e | U | U |
| T008.1.92 | TitleShowAnime | 1 | 92 | 1 | 1 | S2 + 0x106ee | U | U |
| T008.1.98 | TitleShowAnime | 1 | 98 | 1 | 1 | S2 + 0x10b7a | U | U |
| T008.1.102 | TitleShowAnime | 1 | 102 | 2 | 2 | S2 + 0x10c7c | U | U |
| T008.1.104 | TitleShowAnime | 1 | 104 | 1 | 1 | S2 + 0x104b6 | U | U |
| T008.1.108 | TitleShowAnime | 1 | 108 | 1 | 1 | S2 + 0x10d86 | U | U |
| T008.1.110 | TitleShowAnime | 1 | 110 | 1 | 1 | S2 + 0x1125a | U | U |
| T008.1.114 | TitleShowAnime | 1 | 114 | 3 | 3 | S2 + 0x10916 | U | U |
| T008.1.118 | TitleShowAnime | 1 | 118 | 3 | 3 | S2 + 0x105c4 | U | U |
| T008.1.122 | TitleShowAnime | 1 | 122 | 1 | 1 | S2 + 0x107e4 | U | U |
| T008.1.128 | TitleShowAnime | 1 | 128 | 1 | 1 | S279 + 0xbd78 | U | U |
| T008.1.130 | TitleShowAnime | 1 | 130 | 1 | 1 | S2 + 0x10a38 | U | U |
| T008.1.134 | TitleShowAnime | 1 | 134 | 1 | 1 | S2 + 0x11110 | U | U |
| T008.1.138 | TitleShowAnime | 1 | 138 | 3 | 3 | S2 + 0x10fbe | U | U |
| T008.1.154 | TitleShowAnime | 1 | 154 | 1 | 1 | S2 + 0x119ce | U | U |
| T008.1.162 | TitleShowAnime | 1 | 162 | 1 | 1 | S2 + 0x1184c | U | U |
| T008.1.168 | TitleShowAnime | 1 | 168 | 1 | 1 | S279 + 0xc472 | U | U |
| T008.1.264 | TitleShowAnime | 1 | 264 | 1 | 1 | S278 + 0xe1d2 | U | U |
| T008.3.6 | TitleShowAnime | 3 | 6 | 1 | 1 | S258 + 0x9886 | U | U |
| T009.1.18 | GraphicDialog | 1 | 18 | 1 | 1 | S11 + 0x2979e | A | A |
| T010.3.2 | TableTennis | 3 | 2 | 1 | 1 | S3 + 0x18 | U | U |
| T011.3.0 | DagashiSelect | 3 | 0 | 1 | 1 | S5 + 0x18 | U | U |
| T012.1.6 | ShimakingVSScreen | 1 | 6 | 1 | 1 | S2 + 0xcce | U | U |
| T013.3.0 | ShimakingFight | 3 | 0 | 1 | 1 | S2 + 0x1086 | U | U |
| T014.3.2 | ShimakingSelectDeck | 3 | 2 | 2 | 2 | S2 + 0xd5a | U | U |
| T015.1.2 | ShimakingRanking | 1 | 2 | 1 | 1 | S278 + 0xe3fe | U | U |
| T016.1.4 | Mayohiga | 1 | 4 | 2 | 2 | S244 + 0xf8f4 | U | U |
| T016.3.4 | Mayohiga | 3 | 4 | 15 | 11 | S1 + 0x13794 | U | U |
| T017.1.2 | EfButterflyKM0817 | 1 | 2 | 3 | 3 | S159 + 0x20b82 | U | U |
| T018.1.2 | EfButterflyKM0819 | 1 | 2 | 3 | 3 | S165 + 0x9f48 | U | U |
| T019.1.2 | EfButterflySR0821 | 1 | 2 | 5 | 5 | S90 + 0x2ca2 | U | U |
| T020.1.8 | EfButterflyLine01 | 1 | 8 | 2 | 2 | S244 + 0x9ffc | U | U |
| T022.1.2 | BGPanLoop | 1 | 2 | 16 | 16 | S135 + 0x5d62 | U | U |
| T022.1.22 | BGPanLoop | 1 | 22 | 13 | 13 | S135 + 0x5334 | U | U |
| T023.1.2 | BGPanLoop2 | 1 | 2 | 2 | 2 | S135 + 0x6e48 | U | U |
| T023.1.22 | BGPanLoop2 | 1 | 22 | 2 | 2 | S135 + 0x5dc6 | U | U |
| T024.1.2 | GetRecord | 1 | 2 | 361 | 161 | S1 + 0x15f7c | U | U |
| T025.3.0 | PrologueDialog | 3 | 0 | 1 | 1 | S6 + 0x13a | F | P |
| T026.1.10 | EfButterflySR0821_10 | 1 | 10 | 12 | 12 | S90 + 0x12dae | U | U |
| T027.1.8 | EfThrob | 1 | 8 | 4 | 4 | S76 + 0x2ec0 | U | U |
| T027.1.10 | EfThrob | 1 | 10 | 1 | 1 | S386 + 0x1de32 | U | U |
| T028.1.2 | EfButterfly | 1 | 2 | 104 | 104 | S105 + 0xe6e8 | U | U |
| T028.1.24 | EfButterfly | 1 | 24 | 82 | 82 | S105 + 0xe3fc | U | U |
| T029.0.2 | EfButterfly2 | 0 | 2 | 104 | 104 | S105 + 0xe6f2 | U | U |
| T029.1.2 | EfButterfly2 | 1 | 2 | 1 | 1 | S122 + 0x90c8 | U | U |
| T029.1.24 | EfButterfly2 | 1 | 24 | 4 | 4 | S122 + 0x8dfe | U | U |
| T030.0.2 | EfButterflyCmb3 | 0 | 2 | 104 | 104 | S105 + 0xe6fa | U | U |
| T030.1.2 | EfButterflyCmb3 | 1 | 2 | 3 | 3 | S129 + 0x115ee | U | U |
| T031.0.2 | EfButterflyCmb4 | 0 | 2 | 104 | 104 | S105 + 0xe702 | U | U |
| T031.1.2 | EfButterflyCmb4 | 1 | 2 | 9 | 9 | S114 + 0x9bd4 | U | U |
| T032.0.2 | EfButterflyCmb10 | 0 | 2 | 104 | 104 | S105 + 0xe70a | U | U |
| T032.1.2 | EfButterflyCmb10 | 1 | 2 | 4 | 4 | S129 + 0xdb78 | U | U |
| T033.1.2 | EfLightBall | 1 | 2 | 6 | 6 | S105 + 0xe384 | U | U |
| T033.1.10 | EfLightBall | 1 | 10 | 5 | 5 | S105 + 0xe136 | U | U |
| T034.0.2 | EfLightBall2 | 0 | 2 | 6 | 6 | S105 + 0xe38e | U | U |
| T034.1.10 | EfLightBall2 | 1 | 10 | 1 | 1 | S255 + 0x134c | U | U |
| T035.0.2 | EfButterflyRel | 0 | 2 | 104 | 104 | S105 + 0xe712 | U | U |
| T035.1.2 | EfButterflyRel | 1 | 2 | 4 | 4 | S123 + 0x6390 | U | U |
| T036.0.2 | EfButterflyAI | 0 | 2 | 104 | 104 | S105 + 0xe71a | U | U |
| T036.1.2 | EfButterflyAI | 1 | 2 | 1 | 1 | S129 + 0x1358e | U | U |
| T037.1.2 | EfDizzy | 1 | 2 | 16 | 16 | S76 + 0x3258 | U | U |
| T037.1.6 | EfDizzy | 1 | 6 | 9 | 9 | S76 + 0x2f40 | U | U |
| T037.1.8 | EfDizzy | 1 | 8 | 7 | 7 | S199 + 0xe4 | U | U |
| T038.1.2 | EfClimbTrees | 1 | 2 | 1 | 1 | S145 + 0x85e8 | U | U |
| T038.1.4 | EfClimbTrees | 1 | 4 | 4 | 4 | S145 + 0x7a6c | U | U |
| T039.0.36 | FontEffect | 0 | 36 | 1 | 1 | S124 + 0x4b0 | U | U |
| T039.0.42 | FontEffect | 0 | 42 | 2 | 2 | S110 + 0x7ab4 | U | U |
| T039.0.46 | FontEffect | 0 | 46 | 4 | 4 | S110 + 0x7642 | U | U |
| T039.0.48 | FontEffect | 0 | 48 | 2 | 2 | S110 + 0x7256 | U | U |
| T039.0.50 | FontEffect | 0 | 50 | 6 | 6 | S110 + 0x7464 | U | U |
| T039.0.54 | FontEffect | 0 | 54 | 1 | 1 | S124 + 0x404 | U | U |
| T039.0.58 | FontEffect | 0 | 58 | 1 | 1 | S110 + 0x7b9e | U | U |
| T039.0.60 | FontEffect | 0 | 60 | 1 | 1 | S124 + 0xdd2 | U | U |
| T039.0.62 | FontEffect | 0 | 62 | 1 | 1 | S124 + 0x116e | U | U |
| T039.0.64 | FontEffect | 0 | 64 | 2 | 2 | S124 + 0x930 | U | U |
| T039.0.66 | FontEffect | 0 | 66 | 2 | 2 | S110 + 0x79e4 | U | U |
| T039.0.70 | FontEffect | 0 | 70 | 2 | 2 | S110 + 0x7352 | U | U |
| T039.0.84 | FontEffect | 0 | 84 | 1 | 1 | S124 + 0x1490 | U | U |
| T039.0.90 | FontEffect | 0 | 90 | 1 | 1 | S110 + 0x77a8 | U | U |
| T039.1.2 | FontEffect | 1 | 2 | 2 | 2 | S110 + 0x7ce0 | U | U |
| T040.0.16 | AOFontEffect | 0 | 16 | 17 | 17 | S135 + 0x1398c | U | U |
| T040.1.2 | AOFontEffect | 1 | 2 | 1 | 1 | S135 + 0x14788 | U | U |
| T041.0.8 | AOEndFontEffect | 0 | 8 | 48 | 48 | S135 + 0x1ad92 | U | U |
| T043.0.2 | TableTennisCutin | 0 | 2 | 1 | 1 | S63 + 0x5588 | U | U |
| T043.1.2 | TableTennisCutin | 1 | 2 | 9 | 9 | S63 + 0x560e | U | U |
| T044.1.2 | MayoigaLight | 1 | 2 | 8 | 8 | S234 + 0x26c22 | U | U |
| T045.1.2 | ShimamonCard | 1 | 2 | 2 | 2 | S278 + 0x17e9a | U | U |
| T046.1.2 | CGBure | 1 | 2 | 5 | 5 | S279 + 0x1d426 | U | U |
| T047.3.2 | StaffRoll2 | 3 | 2 | 1 | 1 | S245 + 0x19bb8 | U | U |
| T048.3.2 | StaffRoll3 | 3 | 2 | 1 | 1 | S234 + 0x28128 | U | U |
| T049.3.2 | StaffRoll4 | 3 | 2 | 1 | 1 | S279 + 0x20cd8 | U | U |
| T050.0.8 | SCFlash | 0 | 8 | 4 | 4 | S8 + 0x16174 | U | U |
| T050.0.16 | SCFlash | 0 | 16 | 77 | 77 | S283 + 0x12a8 | U | U |
| T050.1.8 | SCFlash | 1 | 8 | 70 | 70 | S2 + 0x4d38 | U | U |
| T050.1.14 | SCFlash | 1 | 14 | 21 | 21 | S2 + 0x6142 | U | U |
| T050.1.16 | SCFlash | 1 | 16 | 10 | 10 | S379 + 0xad12 | U | U |
| T051.3.0 | UmiDialog | 3 | 0 | 1 | 1 | S6 + 0x128 | U | U |
| T052.1.2 | RenderShake | 1 | 2 | 10 | 10 | S2 + 0x1688 | U | U |
| T052.1.6 | RenderShake | 1 | 6 | 10 | 10 | S2 + 0x15f4 | U | U |
| T053.1.32 | MapSelectRB | 1 | 32 | 20 | 20 | S281 + 0x76 | A | A |
| T053.1.38 | MapSelectRB | 1 | 38 | 1 | 1 | S281 + 0x67aa | A | A |
| T053.1.40 | MapSelectRB | 1 | 40 | 1 | 1 | S281 + 0x7cda | A | A |
| T053.1.48 | MapSelectRB | 1 | 48 | 2 | 2 | S281 + 0x5eb8 | A | A |
| T053.1.50 | MapSelectRB | 1 | 50 | 1 | 1 | S281 + 0x6eb0 | A | A |
| T053.1.52 | MapSelectRB | 1 | 52 | 2 | 2 | S281 + 0x74e0 | A | A |
| T054.1.7 | DateEyeCatchMK | 1 | 7 | 8 | 8 | S291 + 0x18 | U | U |
| T055.1.16 | ShimaponSelect | 1 | 16 | 1 | 1 | S415 + 0x76 | U | U |
| T056.1.0 | RBTennisPartnerSelect | 1 | 0 | 1 | 1 | S415 + 0x3a8 | U | U |
| T057.3.0 | RBTennisTournament | 3 | 0 | 3 | 3 | S414 + 0x5d12 | U | U |
| T058.1.2 | RB_mng_table_tennis_flow | 1 | 2 | 3 | 3 | S414 + 0xf742 | U | U |
| T059.1.0 | RBTennisFreeMatch | 1 | 0 | 1 | 1 | S415 + 0x22 | U | U |
| T060.3.0 | StaffRollRBTennis | 3 | 0 | 1 | 1 | S415 + 0x127c | U | U |
| T061.1.2 | TableTennisCutinRB | 1 | 2 | 4 | 4 | S284 + 0x6b2a | U | U |
| T062.0.2 | PataPataRB | 0 | 2 | 1 | 1 | S295 + 0x58ae | U | U |
| T062.1.2 | PataPataRB | 1 | 2 | 1 | 1 | S295 + 0x59e6 | U | U |
| T063.1.2 | BGPanLoopEX | 1 | 2 | 1 | 1 | S406 + 0xd10 | U | U |
| T063.1.22 | BGPanLoopEX | 1 | 22 | 1 | 1 | S406 + 0x1a4 | U | U |
| T064.1.2 | EfButterfly3 | 1 | 2 | 1 | 1 | S406 + 0xd1a | U | U |
| T064.1.24 | EfButterfly3 | 1 | 24 | 1 | 1 | S406 + 0x1d8 | U | U |
| T065.1.2 | BGMove | 1 | 2 | 2 | 2 | S244 + 0xa110 | U | U |
| T066.0.4 | EFFNoise | 0 | 4 | 18 | 18 | S110 + 0x71a6 | U | U |
| T067.1.12 | EFJimaku | 1 | 12 | 30 | 30 | S137 + 0x1f24 | U | U |

## PE 中另有的 44 个名字

这个表保留未映射候选。若对应界面另有会话入口，见[子系统审计](scenarios.md)，不能据此断定 UI 不存在。

| ID | 名称 | PE地址 | 状态 | 判定 |
|---|---|---|---|---|
| PE01 | DebugTenKey | 0x140741270 | U | 原生服务或外部触发候选，不能按脚本 TASK 计数 |
| PE02 | BGMSelect | 0x140741b00 | U | 原生服务或外部触发候选，不能按脚本 TASK 计数 |
| PE03 | Script | 0x140753318 | U | 原生服务或外部触发候选，不能按脚本 TASK 计数 |
| PE04 | Exit | 0x140753328 | U | 原生服务或外部触发候选，不能按脚本 TASK 计数 |
| PE05 | BackToTitle | 0x140753338 | U | 原生服务或外部触发候选，不能按脚本 TASK 计数 |
| PE06 | Screen | 0x140753350 | U | 原生服务或外部触发候选，不能按脚本 TASK 计数 |
| PE07 | MessageWin | 0x140753360 | U | 命中通用任务别名，未被当前脚本表登记 |
| PE08 | BootLogo | 0x140753378 | U | 命中通用任务别名，未被当前脚本表登记 |
| PE09 | Movie | 0x140753388 | U | 原生服务或外部触发候选，不能按脚本 TASK 计数 |
| PE10 | SelectWin | 0x140753398 | U | 命中通用任务别名，未被当前脚本表登记 |
| PE11 | ClearSave | 0x1407533a8 | U | 原生服务或外部触发候选，不能按脚本 TASK 计数 |
| PE12 | LogVoice | 0x1407533b8 | U | 命中通用任务别名，未被当前脚本表登记 |
| PE13 | MessageLog | 0x1407533c8 | U | 命中通用任务别名，未被当前脚本表登记 |
| PE14 | Dialog2 | 0x1407533e0 | U | 原生服务或外部触发候选，不能按脚本 TASK 计数 |
| PE15 | TitleMenu | 0x1407533f0 | U | 命中通用任务别名，未被当前脚本表登记 |
| PE16 | SystemMenu | 0x140753400 | U | 原生服务或外部触发候选，不能按脚本 TASK 计数 |
| PE17 | Options | 0x140753418 | U | 原生服务或外部触发候选，不能按脚本 TASK 计数 |
| PE18 | SaveLoad | 0x140753428 | U | 原生服务或外部触发候选，不能按脚本 TASK 计数 |
| PE19 | Trophy | 0x140753438 | U | 原生服务或外部触发候选，不能按脚本 TASK 计数 |
| PE20 | RecordList | 0x140753448 | U | 原生服务或外部触发候选，不能按脚本 TASK 计数 |
| PE21 | SaveDataMan | 0x140753460 | U | 原生服务或外部触发候选，不能按脚本 TASK 计数 |
| PE22 | DebugConnect | 0x140753478 | U | 原生服务或外部触发候选，不能按脚本 TASK 计数 |
| PE23 | LanguageIndicator | 0x140753490 | U | 原生服务或外部触发候选，不能按脚本 TASK 计数 |
| PE24 | Dialog | 0x1407534a8 | U | 原生服务或外部触发候选，不能按脚本 TASK 计数 |
| PE25 | ManualHelp | 0x1407534b8 | U | 原生服务或外部触发候选，不能按脚本 TASK 计数 |
| PE26 | Manual | 0x1407534d0 | U | 原生服务或外部触发候选，不能按脚本 TASK 计数 |
| PE27 | BootDialog | 0x1407534e0 | U | 原生服务或外部触发候选，不能按脚本 TASK 计数 |
| PE28 | HelpViewer | 0x1407534f8 | U | 原生服务或外部触发候选，不能按脚本 TASK 计数 |
| PE29 | Dialog3 | 0x140753510 | U | 原生服务或外部触发候选，不能按脚本 TASK 计数 |
| PE30 | Options2 | 0x140753520 | U | 原生服务或外部触发候选，不能按脚本 TASK 计数 |
| PE31 | DebugConsole | 0x140753540 | U | 原生服务或外部触发候选，不能按脚本 TASK 计数 |
| PE32 | ShimakingEditDeck | 0x140755828 | U | 原生服务或外部触发候选，不能按脚本 TASK 计数 |
| PE33 | ShimakingLibraryDetail | 0x140755840 | U | 原生服务或外部触发候选，不能按脚本 TASK 计数 |
| PE34 | ShimakingLibrary | 0x140755860 | U | 原生服务或外部触发候选，不能按脚本 TASK 计数 |
| PE35 | ShimakingEditSortDlg | 0x140755878 | U | 原生服务或外部触发候选，不能按脚本 TASK 计数 |
| PE36 | ShimakingEditDeckSaveDlg | 0x140755898 | U | 原生服务或外部触发候选，不能按脚本 TASK 计数 |
| PE37 | ShimakingHelpTask | 0x140755900 | U | 原生服务或外部触发候选，不能按脚本 TASK 计数 |
| PE38 | LanguageList | 0x140759aa8 | U | 原生服务或外部触发候选，不能按脚本 TASK 计数 |
| PE39 | OptionsSampleVoiceAdjust | 0x140759ae8 | U | 原生服务或外部触发候选，不能按脚本 TASK 计数 |
| PE40 | DebugScriptValEdit | 0x14075e548 | U | 原生服务或外部触发候选，不能按脚本 TASK 计数 |
| PE41 | CGGallery | 0x14075edf8 | U | 原生服务或外部触发候选，不能按脚本 TASK 计数 |
| PE42 | Movies | 0x14075ee18 | U | 原生服务或外部触发候选，不能按脚本 TASK 计数 |
| PE43 | Music | 0x14075ee28 | U | 原生服务或外部触发候选，不能按脚本 TASK 计数 |
| PE44 | DebugImageView | 0x14075ee48 | U | 原生服务或外部触发候选，不能按脚本 TASK 计数 |

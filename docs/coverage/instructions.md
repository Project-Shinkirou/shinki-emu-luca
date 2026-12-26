# 指令审计

A0 取自 8b331ad，A1 是当前候选。计数以指令起点为单位。入口列按 S6 + 0x0 的静态图计算。源码链接指向 A1，A0 中已替换的方法按说明追溯。所有偏移均为脚本流内字节偏移。

U 为 Unknown，语义或适用性未知。A 为 Analyzed，静态证据已能界定操作，运行路径缺失。P 为 Partial，已有部分逻辑。I 为 Implemented，列明的局部操作已实现，原版等价仍待证明。F 为 Failed，已找到静态反例。V 为 Passed，需有完整的原版行为证据。本审计没有 V。

| 范围 | N | U | A | P | I | F | V |
|---|---|---|---|---|---|---|---|
| A0 · 全包 | 69 | 6 | 2 | 52 | 2 | 7 | 0 |
| A0 · 入口图 | 62 | 5 | 1 | 47 | 2 | 7 | 0 |
| A1 · 全包 | 69 | 6 | 2 | 55 | 2 | 4 | 0 |
| A1 · 入口图 | 62 | 5 | 1 | 50 | 2 | 4 | 0 |

只有 GOTO 的本地目标跳转和 PRIORITY 的数值写入与升序消费按所列窄范围判 I。它们的完整原生语义仍未闭合。模板声明或映射表只有在存在消费路径时才记为实现。更多条件、操作数和结局见[分支表](branches.md)、[控制流](flow.md)和[子系统](scenarios.md)。

## 有记录的 69 种指令

| 编号 | 名称 | flag | 全包 | 入口 | A0 | A1 | A1源码 | 静态结论与证据缺口 |
|---|---|---|---|---|---|---|---|---|
| OP000 | EQU | 0/1 | 11,111 | 10,815 | F | P | [assign](../../Source/Families/shinki-emu-luca/src/vm/state.rs#L1178) | A0 对 10,744 个立即数不赋值，367 个内联表达式后都没有它强制要求的偏移字。A1 接受两种长度，仍有 196 个带原生调用的赋值点无法求值，含 134 个目标为 0 的副作用调用。 |
| OP001 | EQUN | 0/1 | 2,820 | 1,136 | P | P | [equn_second_variant](../../Source/Families/shinki-emu-luca/src/vm/state.rs#L1336) | 直接写带符号短整数，负基址求下标后写入。56 条索引式与直接式分开，越界、变量银行和启动值未证。 |
| OP003 | ADD | 0/1 | 427 | 427 | F | P | [assign](../../Source/Families/shinki-emu-luca/src/vm/state.rs#L1178) | 427 条都是 0x7ffe 立即数，A0 只走表达式，A1 加到目标变量。溢出策略与原机未对应。 |
| OP004 | SUB | 1 | 1 | 1 | F | P | [assign](../../Source/Families/shinki-emu-luca/src/vm/state.rs#L1178) | 唯一一条在槽 256，A0 不处理立即数，A1 按有符号数减。边界行为仍未知。 |
| OP011 | VARSTR | 0/1 | 571 | 538 | P | P | [varstr](../../Source/Families/shinki-emu-luca/src/vm/state.rs#L1487) | 低槽存脚本号与文本号，高槽存三语字符串。调用者命名空间、条件中的字符串与正文替换各自独立。 |
| OP015 | GOTO | 0/1 | 3,784 | 2,666 | I | I | [parse_action](../../Source/Families/shinki-emu-luca/src/vm/exec.rs#L1774) | 4 字节小端目标，当前流内按字节定位并拒绝非指令边界。所有静态目标存在。这里只认可本地跳转。 |
| OP017 | GOSUB | 0/1 | 183 | 161 | P | P | [parse_action](../../Source/Families/shinki-emu-luca/src/vm/exec.rs#L1774) | 2 字节辅助字加 4 字节目标，压入下一 PC。辅助字用途、栈界限和异常返回仍需证据。 |
| OP018 | IFY | 0/1 | 7 | 6 | P | P | [parse_action](../../Source/Families/shinki-emu-luca/src/vm/exec.rs#L1774) | 真值跳转。7 处中 3 处含原生调用，不能求值时顺序前进，丢掉真分支。 |
| OP019 | IFN | 0/1 | 3,787 | 2,772 | P | P | [parse_action](../../Source/Families/shinki-emu-luca/src/vm/exec.rs#L1774) | 假值跳转。261 处带原生调用，未解时顺序前进。A1 增加两个下标读取和三个字符串条件的相应语法。 |
| OP021 | JUMP | 1 | 219 | 0 | P | P | [parse_action](../../Source/Families/shinki-emu-luca/src/vm/exec.rs#L1774) | 带名换脚本，208 条带偏移，11 条从头进入。全在调试流，不能从场景入口证明调用者栈语义。 |
| OP022 | FARCALL | 0/1 | 1,493 | 1,081 | P | P | [apply_outcome](../../Source/Families/shinki-emu-luca/src/vm/exec.rs#L1486) | 脚本名与入口偏移可解析，返回帧保存调用者。参数传递、嵌套上下文及原生回调边界未证。 |
| OP023 | FARRETURN | 0/1 | 996 | 965 | P | P | [apply_outcome](../../Source/Families/shinki-emu-luca/src/vm/exec.rs#L1486) | 非空栈弹回调用者。空栈顺序前进，独立扫描脚本会越过子程序边界，不能视作章节完成。 |
| OP025 | END | 0/1/3 | 440 | 17 | P | P | [apply_outcome](../../Source/Families/shinki-emu-luca/src/vm/exec.rs#L1486) | 返回 Ended。三种 flag 的游戏层清关标志、结局回标题、解锁和下一周目不由该返回值证明。 |
| OP026 | STARTUP_BETGIN | 0 | 416 | 1 | P | P | [parse_action](../../Source/Families/shinki-emu-luca/src/vm/exec.rs#L1774) | 只检查空操作数布局并前进。416 个流带启动段，主入口图只经过一个开头，其他流常从段后进入。 |
| OP027 | STARTUP_END | 0 | 416 | 1 | P | P | [parse_action](../../Source/Families/shinki-emu-luca/src/vm/exec.rs#L1774) | 仅验证空体，启动阶段提交顺序和初始化副作用未证。 |
| OP029 | VARSTR_SET | 1 | 221 | 0 | P | P | [varstr_set](../../Source/Families/shinki-emu-luca/src/vm/state.rs#L1747) | 声明包含来源标签、文本号和三语槽。标签被跳过，只按总表 ID 保存，且正常入口未见自动安装。 |
| OP030 | VARSTR_ALLOC | 1 | 12 | 0 | P | P | [varstr_alloc](../../Source/Families/shinki-emu-luca/src/vm/state.rs#L2000) | 读取三语容量。声明流未自动执行，UTF-16 单位与 Rust 字符数还需区分。 |
| OP031 | ARFLAGSET | 1 | 419 | 0 | P | P | [apply_arflagset](../../Source/Families/shinki-emu-luca/src/vm/flag.rs#L118) | 两种长度写入 AR 表。417 条在独立声明流，另两条在辅助流。没有发现把该表接入启动已读恢复的调用。 |
| OP034 | SHAKELIST_SET | 1 | 1 | 0 | P | P | [store_table](../../Source/Families/shinki-emu-luca/src/vm/state.rs#L1115) | 仅留存原始表数据。未见启动装载、播放端消费和快照恢复。 |
| OP035 | SCISSOR_TRIANGLELIST_SET | 1 | 24 | 0 | A | A | [semantic_from_name](../../Source/Families/shinki-emu-luca/src/script/opcode.rs#L452) | 独立表有 24 个编号，每条两组三角形坐标。没有语义映射。裁剪模板引用基数、顶点绕序和边界规则未证。 |
| OP036 | MESSAGE | 3 | 96,776 | 95,167 | P | P | [decode_message](../../Source/Families/shinki-emu-luca/src/vm/message.rs#L230) | 解析语音号、三语槽和原样尾部。155 条三槽全空会直接确认，尾字、语音等待、控制码、日志与已读均需逐项核对。 |
| OP037 | MESSAGE_CLEAR | 0/1 | 66 | 65 | P | P | [decode_with](../../Source/Families/shinki-emu-luca/src/vm/message.rs#L163) | 空体生成清除事件。清窗、语音与输入门控的相对时序未证。 |
| OP038 | MESSAGE_WAIT | 0/1 | 3 | 3 | P | P | [prepare_one](../../Source/Families/shinki-emu-luca/src/vm/exec.rs#L948) | 三条空体。交互模式挂起消息，非交互模式走时钟分支，不能互相代证。 |
| OP040 | SELECT | 1 | 185 | 185 | F | P | [localized](../../Source/Families/shinki-emu-luca/src/text/select.rs#L172) | 185 处共 486 个序位，三语数量与声明一致。A0 只拆第一个语言槽。A1 依语言重建并保留序号，隐藏项、取消和零基回写仍需复核。 |
| OP041 | CLOSE_WINDOW | 0/1 | 8,975 | 8,965 | P | P | [decode_close_window](../../Source/Families/shinki-emu-luca/src/vm/message.rs#L420) | 有 0、2、3 字节体。参数有解析，淡出、窗口组和阻塞语义没有完整对照。 |
| OP043 | LOG_BEGIN | 3 | 226 | 226 | P | P | [decode_log_begin](../../Source/Families/shinki-emu-luca/src/vm/message.rs#L448) | 日志开头带文本与元数据。重复调用、条件展开、回放与还原未证。 |
| OP045 | LOG_END | 0/1 | 226 | 226 | P | P | [decode_log_end](../../Source/Families/shinki-emu-luca/src/vm/message.rs#L518) | 三种体长。记录结束码，清理 auto 与 skip 依前一条指令。状态组合和分支顺序未证。 |
| OP046 | VOICE | 1 | 10 | 10 | P | P | [decode_with](../../Source/Families/shinki-emu-luca/src/vm/audio.rs#L374) | 10 个空体使用最近一条语音号。是否应等待、停止、重播以及空语音如何处理未证。 |
| OP048 | WAIT_COUNT | 1 | 2 | 2 | P | P | [prepare_one](../../Source/Families/shinki-emu-luca/src/vm/exec.rs#L948) | 两处都含计数和负标志。启用后使用无限截止时间，显式跳过可清除，没有看到按计数自动解除的通路。 |
| OP050 | WAIT_TEXTFEED | 0 | 1 | 1 | P | P | [finish_textfeed](../../Source/Families/shinki-emu-luca/src/vm/exec.rs#L377) | 一处等待文字完成，依赖窗口 idle。跳过、语音、暂停和重入仍需对照。 |
| OP052 | FFSTOP | 0/1 | 29 | 25 | P | P | [apply_ffstop](../../Source/Families/shinki-emu-luca/src/vm/state.rs#L229) | 按有符号字节清理等待状态。没有证明对应全部快进、音频和动画终止语义。 |
| OP053 | INIT | 0/1 | 9,741 | 9,734 | P | P | [apply_init](../../Source/Families/shinki-emu-luca/src/scene/mod.rs#L335) | 支持按层和按组初始化。负分组、遮罩、位置复用与事件消费仍须核对。 |
| OP054 | STOP | 0/1 | 24 | 24 | P | P | [apply_with](../../Source/Families/shinki-emu-luca/src/vm/flag.rs#L45) | 生成 Stop 控制事件，界面控制分支仅消费跳过范围。24 个停止点未见实际停止处理。 |
| OP055 | IMAGELOAD | 0/1 | 20,861 | 20,829 | P | P | [apply_imageload](../../Source/Families/shinki-emu-luca/src/scene/mod.rs#L502) | 四种操作数布局。A0 只取静图和单独电影面。A1 增加场景 MVT，逻辑尺寸、透明平面、循环和组标志仍有假设。 |
| OP056 | IMAGEUPDATE | 0/1 | 24,700 | 24,688 | P | P | [apply_imageupdate](../../Source/Families/shinki-emu-luca/src/scene/mod.rs#L591) | 含 4 和 5 字节体。更换立绘和表情依赖元数据，另有 65002 引用未找到提供者。 |
| OP058 | MOVE | 0/1 | 8,907 | 8,905 | P | P | [apply_move](../../Source/Families/shinki-emu-luca/src/scene/mod.rs#L699) | 11 和 15 字节体有六种标志字。实现用线性补间，279 条负组更新独立底图位置，合成端缺少组位移消费。 |
| OP060 | ROT | 0 | 6 | 6 | P | P | [apply_rot](../../Source/Families/shinki-emu-luca/src/scene/mod.rs#L813) | 读取浮点角度与时长。中心点、单位、归一化和插值未完整确定。 |
| OP062 | FADE | 0/1 | 6,565 | 6,564 | P | P | [apply_fade](../../Source/Families/shinki-emu-luca/src/scene/mod.rs#L858) | 按透明度和时长线性变化。35 条长体还有额外数据，负组、叠加及停止未证。 |
| OP063 | SCALE | 0/1 | 1,710 | 1,710 | P | P | [apply_scale](../../Source/Families/shinki-emu-luca/src/scene/mod.rs#L1302) | 解析六种体长。934 条长体含第 12 字节之后的数据，通用路径只取前两个比例，锚点与缓动未证。 |
| OP065 | SHAKELIST | 0 | 1 | 1 | U | U | [semantic_from_name](../../Source/Families/shinki-emu-luca/src/script/opcode.rs#L452) | 槽 414 唯一表驱动振动指令无映射，列表、轴向和停止语义未知。 |
| OP070 | MCSHAKE | 1 | 1 | 1 | U | U | [semantic_from_name](../../Source/Families/shinki-emu-luca/src/script/opcode.rs#L452) | 槽 414 与 SHAKELIST 相邻，一条 12 字节体。多通道振动的具体参数和重叠方式未知。 |
| OP072 | WAIT | 0/1 | 12,690 | 12,669 | P | P | [parse_wait](../../Source/Families/shinki-emu-luca/src/vm/exec.rs#L1689) | 空体、正帧数和附加标志均出现。A0 空体为一帧，A1 还看场景转场。19 个负时长退化处理，完整等待条件未证。 |
| OP074 | DRAW | 0/1 | 41,912 | 41,883 | P | P | [apply_draw](../../Source/Families/shinki-emu-luca/src/scene/mod.rs#L362) | A0 记录字段但没有场景切换合成。A1 依据首字做交叉淡变，长体样式、快照时刻和多个 DRAW 同帧仍未证。 |
| OP075 | WIPE | 0/1 | 147 | 147 | P | P | [apply_wipe](../../Source/Families/shinki-emu-luca/src/scene/mod.rs#L900) | 四种样式、六张遮罩。A0 只记录转场，A1 根据方向和固定斜率混色，与原着色器的透明度通道和曲线存在差距。 |
| OP079 | SCISSOR | 0 | 103 | 103 | F | F | [apply_scissor](../../Source/Families/shinki-emu-luca/src/scene/mod.rs#L1127) | 103 条首字节全部为负组，函数全部提前返回 Applied。47 条模板引用加 56 条矩形体均无写入。 |
| OP084 | BMODE | 0/1 | 693 | 693 | P | P | [apply_bmode](../../Source/Families/shinki-emu-luca/src/scene/mod.rs#L954) | 四种模式写到高位。源 alpha、目标 alpha、线性空间和混合方程仍需对照着色器。 |
| OP087 | DISP | 1 | 3 | 3 | P | P | [apply_disp](../../Source/Families/shinki-emu-luca/src/scene/mod.rs#L659) | 样本三条零值写可见。其他值未证，显隐位与初始化的关系未证。 |
| OP088 | MASK | 0 | 58 | 56 | P | P | [apply_mask](../../Source/Families/shinki-emu-luca/src/scene/mod.rs#L973) | 58 条记录写入遮罩编号和开关，CPU 合成未读这两个字段。 |
| OP090 | SEPIA | 0/1 | 592 | 592 | F | F | [apply_sepia](../../Source/Families/shinki-emu-luca/src/scene/mod.rs#L1013) | 592 个点中 570 个负组直接返回。其余使用固定褐色调矩阵，未接全局色阶、偏移和伽马。 |
| OP091 | SEPIA_COLOR | 0/1 | 186 | 186 | A | A | [semantic_from_name](../../Source/Families/shinki-emu-luca/src/script/opcode.rs#L452) | 186 条两类九字节体，无映射。PE 内着色器有 sepia color、offset、gamma 参数，当前未与脚本连接。 |
| OP092 | CUSTOMMOVE | 0/1 | 2,162 | 2,162 | F | F | [apply_custommove](../../Source/Families/shinki-emu-luca/src/scene/mod.rs#L1443) | 2,162 个点生成零时长预设，应用补间时 CustomMove 分支为空。 |
| OP093 | SWAP | 0/1 | 27 | 27 | P | P | [apply_swap](../../Source/Families/shinki-emu-luca/src/scene/mod.rs#L1213) | 交换两个图层记录。补间属主、特殊 ID 和顺序影响未验证。 |
| OP094 | ADDCOLOR | 0 | 1 | 1 | U | U | [apply_color_noop](../../Source/Families/shinki-emu-luca/src/scene/mod.rs#L1246) | 一条 5 字节体在目标变体直接报 Unrecorded。样本颜色分量为零，缺少非零语义证据。 |
| OP096 | SATURATION | 0 | 2 | 2 | P | P | [apply_saturation](../../Source/Families/shinki-emu-luca/src/scene/mod.rs#L1042) | 两条 half 浮点调整。归一化、色彩权重与处理顺序未证。 |
| OP098 | PRIORITY | 0/1 | 69 | 69 | I | I | [apply_priority](../../Source/Families/shinki-emu-luca/src/scene/mod.rs#L643) | 按二字节层号设置优先级，合成按优先级升序。只认可该写入与消费，同优先级排序另列。 |
| OP100 | EVSCROLL | 0 | 956 | 956 | P | P | [apply_evscroll](../../Source/Families/shinki-emu-luca/src/scene/mod.rs#L1416) | 956 处只设滚动值。渲染器不读取 Scene.scroll，无法证明卷轴画面。 |
| OP101 | COLORLEVEL | 1 | 1 | 1 | P | P | [apply_colorlevel](../../Source/Families/shinki-emu-luca/src/scene/mod.rs#L1107) | 一条六字节操作写四通道乘数。原着色器还涉及插值，分量映射与叠层未证。 |
| OP106 | QUAKE | 0/1 | 946 | 946 | P | P | [apply_quake](../../Source/Families/shinki-emu-luca/src/scene/mod.rs#L1375) | 13 和 17 字节体均出现。只取部分字段，位移线性衰减，未证实频率、方向和停止。 |
| OP107 | BGM | 0/1 | 4,561 | 4,548 | P | P | [decode_bgm_operands](../../Source/Families/shinki-emu-luca/src/vm/audio.rs#L442) | A0 缺九字节形式，A1 留下尾部并读循环标记。空体、控制标志、淡变单位与有声同步未证。 |
| OP113 | SE | 0/1 | 4,460 | 4,295 | P | F | [decode_se](../../Source/Families/shinki-emu-luca/src/vm/audio.rs#L510) | A0 漏掉短体和零 ID 控制。A1 增加淡变与循环，但严格按类别过滤会排除槽 99 两个只存在于语音包的引用。 |
| OP115 | SE_WAIT | 1 | 1 | 1 | P | P | [prepare_one](../../Source/Families/shinki-emu-luca/src/vm/exec.rs#L948) | 仅一处。当前任一效果声槽活跃即可导致不可跳过的无限等待，没有就绪重判。 |
| OP118 | VOLUME | 0/1 | 72 | 72 | P | P | [apply_volume](../../Source/Families/shinki-emu-luca/src/audio/mixer.rs#L423) | 读取目标、声道、半精度增益和时长。混音器直接按采样帧使用时长，单位没有原版依据。 |
| OP119 | MOVIE | 3 | 10 | 10 | P | P | [decode_with](../../Source/Families/shinki-emu-luca/src/vm/movie.rs#L45) | 10 处电影，九处指定纹理面，一处没有。普通电影只保留轮询批的最后一张视频帧，未见音轨接入与完成阻塞。 |
| OP120 | SETCGFLAG | 0/1 | 9,913 | 8,755 | P | P | [apply_with](../../Source/Families/shinki-emu-luca/src/vm/flag.rs#L45) | 记录 CG 标志，二维和附零变体都出现。图库解锁、全局提交和重启时恢复未闭合。 |
| OP122 | TROPHY | 1 | 12 | 12 | U | U | [apply_with_script_slot](../../Source/Families/shinki-emu-luca/src/vm/state.rs#L983) | 12 个奖杯点走 A 变体未实现分支。没有确认成就、记录与本地进度间的映射。 |
| OP123 | SETBGMFLAG | 0/1 | 163 | 11 | P | P | [apply_with](../../Source/Families/shinki-emu-luca/src/vm/flag.rs#L45) | 记录 BGM 标志，两类长度。乐曲鉴赏、解锁范围、全局提交未证。 |
| OP124 | TASK | 0/1/3 | 2,231 | 1,967 | P | P | [dispatch_new](../../Source/Families/shinki-emu-luca/src/task.rs#L733) | 67 个任务名中 64 个有调用，通用处理器与表内名称没有交集。另有两个会话层拦截，详见任务表。 |
| OP125 | PRINTF | 1 | 1 | 1 | U | U | [prepare_one](../../Source/Families/shinki-emu-luca/src/vm/exec.rs#L948) | 槽 281 中一处只计诊断后前进。是否仅用于调试输出未证。 |
| OP126 | DIALOG | 1 | 5 | 0 | U | U | [prepare_one](../../Source/Families/shinki-emu-luca/src/vm/exec.rs#L948) | 五处均在槽 417 的辅助流程，计诊断后跳过。对话框输入、回写与取消未实现。 |

## 只有 PE 名称的 68 种候选

保留候选，不把未观察到的指令从引擎库存中删除。另两个数字依次为样本 C、D 的同名序号，缺项记为 —。序号相同也没有证明操作数布局兼容。NoOp 表示当前分派仅确认并前进。

| 编号 | 名称 | Rust分派 | C/D序号 | 状态 | 证据范围 |
|---|---|---|---|---|---|
| OP002 | EQUV | NoOp | 2 / 2 | U | 没有包内记录。原生调用、附加内容与错误分支适用性未知。 |
| OP005 | MUL | Mul | 5 / 5 | U | 没有包内记录。原生调用、附加内容与错误分支适用性未知。 |
| OP006 | DIV | Div | 6 / 6 | U | 没有包内记录。原生调用、附加内容与错误分支适用性未知。 |
| OP007 | MOD | Mod | 7 / 7 | U | 没有包内记录。原生调用、附加内容与错误分支适用性未知。 |
| OP008 | AND | And | 8 / 8 | U | 没有包内记录。原生调用、附加内容与错误分支适用性未知。 |
| OP009 | OR | Or | 9 / 9 | U | 没有包内记录。原生调用、附加内容与错误分支适用性未知。 |
| OP010 | RANDOM | Random | 10 / 10 | U | 没有包内记录。原生调用、附加内容与错误分支适用性未知。 |
| OP012 | VARSTR_ADD | VarStrAdd | — / 12 | U | 没有包内记录。原生调用、附加内容与错误分支适用性未知。 |
| OP013 | SET | Set | 12 / 13 | U | 没有包内记录。原生调用、附加内容与错误分支适用性未知。 |
| OP014 | FLAGCLR | Flagclr | 13 / 14 | U | 没有包内记录。原生调用、附加内容与错误分支适用性未知。 |
| OP016 | ONGOTO | Ongoto | 15 / 16 | U | 没有包内记录。原生调用、附加内容与错误分支适用性未知。 |
| OP020 | RETURN | Return | 19 / 20 | U | 没有包内记录。原生调用、附加内容与错误分支适用性未知。 |
| OP024 | JUMPPOINT | 无映射 | 23 / 24 | U | 没有包内记录。原生调用、附加内容与错误分支适用性未知。 |
| OP028 | TASKSCRVAR | TaskScrVar | — / — | U | 没有包内记录。原生调用、附加内容与错误分支适用性未知。 |
| OP032 | COLORBG_SET | ColorBgSet | 28 / 31 | U | 没有包内记录。原生调用、附加内容与错误分支适用性未知。 |
| OP033 | SPLINE_SET | SplineSet | 29 / 32 | U | 没有包内记录。原生调用、附加内容与错误分支适用性未知。 |
| OP039 | MESSAGE_AR_SET | MessageArSet | — / — | U | 没有包内记录。原生调用、附加内容与错误分支适用性未知。 |
| OP042 | FADE_WINDOW | FadeWindow | — / 40 | U | 没有包内记录。原生调用、附加内容与错误分支适用性未知。 |
| OP044 | LOG_BREAK | LogBreak | — / — | U | 没有包内记录。原生调用、附加内容与错误分支适用性未知。 |
| OP047 | VOICE_STOP | VoiceStop | — / 45 | U | 没有包内记录。原生调用、附加内容与错误分支适用性未知。 |
| OP049 | WAIT_TIME | WaitTime | 40 / 47 | U | 没有包内记录。原生调用、附加内容与错误分支适用性未知。 |
| OP051 | COUNTER_WAIT | CounterWait | — / — | U | 没有包内记录。原生调用、附加内容与错误分支适用性未知。 |
| OP057 | ARC | 无映射 | 46 / 54 | U | 没有包内记录。原生调用、附加内容与错误分支适用性未知。 |
| OP059 | MOVE_SKIP | MoveSkip | — / — | U | 没有包内记录。原生调用、附加内容与错误分支适用性未知。 |
| OP061 | PEND | 无映射 | 50 / 57 | U | 没有包内记录。原生调用、附加内容与错误分支适用性未知。 |
| OP064 | SHAKE | Shake | 53 / 60 | U | 没有包内记录。原生调用、附加内容与错误分支适用性未知。 |
| OP066 | BASE | Base | 55 / 62 | U | 没有包内记录。原生调用、附加内容与错误分支适用性未知。 |
| OP067 | MCMOVE | 无映射 | 56 / 63 | U | 没有包内记录。原生调用、附加内容与错误分支适用性未知。 |
| OP068 | MCARC | 无映射 | 57 / 64 | U | 没有包内记录。原生调用、附加内容与错误分支适用性未知。 |
| OP069 | MCROT | 无映射 | 58 / 65 | U | 没有包内记录。原生调用、附加内容与错误分支适用性未知。 |
| OP071 | MCFADE | 无映射 | 60 / 67 | U | 没有包内记录。原生调用、附加内容与错误分支适用性未知。 |
| OP073 | WAIT_BSKIP | WaitBskip | — / 69 | U | 没有包内记录。原生调用、附加内容与错误分支适用性未知。 |
| OP076 | FRAMEON | NoOp | 64 / 72 | U | 没有包内记录。原生调用、附加内容与错误分支适用性未知。 |
| OP077 | FRAMEOFF | NoOp | 65 / 73 | U | 没有包内记录。原生调用、附加内容与错误分支适用性未知。 |
| OP078 | FW | NoOp | 66 / 74 | U | 没有包内记录。原生调用、附加内容与错误分支适用性未知。 |
| OP080 | DELAY | Delay | 68 / 76 | U | 没有包内记录。原生调用、附加内容与错误分支适用性未知。 |
| OP081 | RASTER | Raster | 69 / 77 | U | 没有包内记录。原生调用、附加内容与错误分支适用性未知。 |
| OP082 | TONE | Tone | 70 / 78 | U | 没有包内记录。原生调用、附加内容与错误分支适用性未知。 |
| OP083 | SCALECOSSIN | 无映射 | 71 / 79 | U | 没有包内记录。原生调用、附加内容与错误分支适用性未知。 |
| OP085 | SIZE | 无映射 | 73 / 81 | U | 没有包内记录。原生调用、附加内容与错误分支适用性未知。 |
| OP086 | SPLINE | 无映射 | 74 / 82 | U | 没有包内记录。原生调用、附加内容与错误分支适用性未知。 |
| OP089 | FACE | 无映射 | — / 85 | U | 没有包内记录。原生调用、附加内容与错误分支适用性未知。 |
| OP095 | SUBCOLOR | SubColor | — / 91 | U | 没有包内记录。原生调用、附加内容与错误分支适用性未知。 |
| OP097 | CONTRAST | Contrast | — / — | U | 没有包内记录。原生调用、附加内容与错误分支适用性未知。 |
| OP099 | UVWH | Uvwh | — / 94 | U | 没有包内记录。原生调用、附加内容与错误分支适用性未知。 |
| OP102 | NEGA | Nega | — / 97 | U | 没有包内记录。原生调用、附加内容与错误分支适用性未知。 |
| OP103 | TONECURVE | Tonecurve | — / — | U | 没有包内记录。原生调用、附加内容与错误分支适用性未知。 |
| OP104 | SKIP_SCOPE_BEGIN | SkipScopeBegin | — / — | U | 没有包内记录。原生调用、附加内容与错误分支适用性未知。 |
| OP105 | SKIP_SCOPE_END | SkipScopeEnd | — / — | U | 没有包内记录。原生调用、附加内容与错误分支适用性未知。 |
| OP108 | BGM_WAIT_START | BgmWaitStart | — / — | U | 没有包内记录。原生调用、附加内容与错误分支适用性未知。 |
| OP109 | BGM_WAIT_FADE | BgmWaitFade | — / — | U | 没有包内记录。原生调用、附加内容与错误分支适用性未知。 |
| OP110 | BGM_PUSH | BgmPush | — / 102 | U | 没有包内记录。原生调用、附加内容与错误分支适用性未知。 |
| OP111 | BGM_POP | BgmPop | — / 103 | U | 没有包内记录。原生调用、附加内容与错误分支适用性未知。 |
| OP112 | BGM_ASYNC_FADE_STOP | BgmAsyncFadeStop | — / — | U | 没有包内记录。原生调用、附加内容与错误分支适用性未知。 |
| OP114 | SE_STOP | SeStop | 82 / 105 | U | 没有包内记录。原生调用、附加内容与错误分支适用性未知。 |
| OP116 | SE_WAIT_COUNT | SeWaitCount | — / 107 | U | 没有包内记录。原生调用、附加内容与错误分支适用性未知。 |
| OP117 | SE_WAIT_FADE | SeWaitFade | — / — | U | 没有包内记录。原生调用、附加内容与错误分支适用性未知。 |
| OP121 | EX | Ex | 87 / 111 | U | 没有包内记录。原生调用、附加内容与错误分支适用性未知。 |
| OP127 | VIB_PLAY | VibPlay | — / 116 | U | 没有包内记录。原生调用、附加内容与错误分支适用性未知。 |
| OP128 | VIB_FILE | NoOp | — / — | U | 没有包内记录。原生调用、附加内容与错误分支适用性未知。 |
| OP129 | VIB_STOP | VibStop | — / — | U | 没有包内记录。原生调用、附加内容与错误分支适用性未知。 |
| OP130 | CHAR_VOLUME | CharVolume | — / — | U | 没有包内记录。原生调用、附加内容与错误分支适用性未知。 |
| OP131 | SCENE_REPLAY_END | SceneReplayEnd | — / — | U | 没有包内记录。原生调用、附加内容与错误分支适用性未知。 |
| OP132 | SAVE_THUMBNAIL | SaveThumbnail | — / — | U | 没有包内记录。原生调用、附加内容与错误分支适用性未知。 |
| OP133 | TEXTURE_PREFETCH | NoOp | — / — | U | 没有包内记录。原生调用、附加内容与错误分支适用性未知。 |
| OP134 | CLOSE_PRELOAD_FILE | NoOp | — / — | U | 没有包内记录。原生调用、附加内容与错误分支适用性未知。 |
| OP135 | CLEAR_UNDO_INFO | NoOp | — / — | U | 没有包内记录。原生调用、附加内容与错误分支适用性未知。 |
| OP136 | BACKJUMP_LOG_RESTORE_POINT | NoOp | — / — | U | 没有包内记录。原生调用、附加内容与错误分支适用性未知。 |

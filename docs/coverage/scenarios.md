# 子系统与状态转换

本页只用样本、IDA 静态数据与源码。A0 是仓库基线，A1 是冻结的本地候选。UI01 至 UI11 表示样本 A 的不同状态分支，CZ01 为独立资源 B。单元测试和演示素材未用作对照。指令、任务、原生调用与本页有交集，不能相加计算总体覆盖度。

U 为 Unknown，语义或适用性未知。A 为 Analyzed，静态证据已能界定操作，运行路径缺失。P 为 Partial，已有部分逻辑。I 为 Implemented，列明的局部操作已实现，原版等价仍待证明。F 为 Failed，已找到静态反例。V 为 Passed，需有完整的原版行为证据。本审计没有 V。

| 范围 | N | U | A | P | I | F | V |
|---|---|---|---|---|---|---|---|
| A0 · A | 76 | 6 | 0 | 48 | 0 | 22 | 0 |
| A1 · A | 76 | 5 | 0 | 52 | 1 | 18 | 0 |
| A1 · B | 1 | 0 | 0 | 1 | 0 | 0 | 0 |

F 标在存在静态冲突的状态上，包括操作数格式矛盾、未消费状态和待恢复状态不一致。I 仅表明在指定源码版本上所述单项契约可对齐，未推断动态装载。源码链接指向候选。本次没有用运行结果验证原版 UI、帧、声音或设备行为。

## UI01 入口、ABI 与资源发现

| ID | 状态或入口 | A0 | A1 | 代码 | 证据和缺口 |
|---|---|---|---|---|---|
| UI01.a | Manager 与核心描述符 | F | I | [build_descriptor](../../Source/Families/shinki-emu-luca/src/native.rs#L225) | A0 依赖 86b0619，CORE_LAYOUT 低位 0001，族 ID luca。Manager 4f4cf2a 依赖 d6606c3，低位 0002，识别族 luca-system。A1 改用后者、behavior 查询及相同族 ID。插件 ID 与存档命名空间保留。 |
| UI01.b | 有效包头但没有场景包 | F | F | [open](../../Source/Families/shinki-emu-luca/src/native.rs#L429) | probe 仅检查候选 PAK 结构。若核心找不到引导脚本或资源，open 调用 record_boot_failure，随后仍登记句柄并返回 OK。不能用识别成功替代游戏打开成功。 |
| UI01.c | 多个可执行文件 | P | P | [discover_engine](../../Source/Families/shinki-emu-luca/src/discovery.rs#L227) | 按路径排序，第一份有指令表的 PE 优先，其他可解析 PE 保留为回退。A1 避免重复建档，尚无原版多候选选择依据。 |
| UI01.d | 缺少助记符表 | P | P | [from_engine_profile](../../Source/Families/shinki-emu-luca/src/script/profile.rs#L225) | 没有表时落回 DEFAULT 指令顺序，和 from_engine_profile 注释所称空表不符。仅凭 PAK 签名不能断定 VM。 |
| UI01.e | 目录身份和存档根 | P | P | [game_id](../../Source/Families/shinki-emu-luca/src/family.rs#L205) | 游戏 ID 取根目录末段。同名目录、移动或改名可影响存档关联。配置根、宿主数据根与相对路径有不同解析路径。 |
| UI01.f | 版本配置与跨会话隔离 | P | P | [runtime_resource_component](../../Source/Families/shinki-emu-luca/src/profile.rs#L45) | A1 主模型按 PE 摘要选择。默认资源目录和补丁目录仍经 from_env 与 LazyLock 读取，配置文件名扫描也直接读环境。不同可执行文件之间仍有共享状态。 |
| UI01.g | 包索引与同名资源 | P | P | [open_with_options](../../Source/Families/shinki-emu-luca/src/profile.rs#L669) | A1 小索引按 data_offset 一次读入。命名查找、图像字、音频字、语言变体和嵌入覆盖使用不同优先级。能验证字节范围，覆盖顺序未证。 |
| UI01.h | 配置项对实际行为的作用 | F | F | [config_fields](../../Source/Families/shinki-emu-luca/src/family.rs#L80) | font_fallback、skip_movie 有描述项，未见值在打开链中改变字体提供者或 MOVIE 调度。 |

## UI02 开机、标题与菜单

| ID | 状态或入口 | A0 | A1 | 代码 | 证据和缺口 |
|---|---|---|---|---|---|
| UI02.a | 徽标播放、跳过与取消 | P | P | [ticks_to_micros](../../Source/Families/shinki-emu-luca/src/ui/boot_logo.rs#L108) | 有可跳过的徽标播放器。时长与顺序含回退，静态任务名无法确认过场时刻、连按和取消状态。 |
| UI02.b | 初始标题和背景选择 | P | P | [discover_with_names_layout](../../Source/Families/shinki-emu-luca/src/ui/title.rs#L390) | A0 从名称、尺寸、亮度和不完整 PE 引用中选图，A1 以摘要绑定列表筛选图层。未证明进度改变时换背景的判定、动画起点或 BGM 选择。 |
| UI02.c | 无焦点确认键 | P | P | [advance_frontend](../../Source/Families/shinki-emu-luca/src/session.rs#L6886) | A0 没有选中项时忽略确认，A1 默认选中首项，无焦点确认也会选首项。是否应自动选中未知。 |
| UI02.d | 标题按钮和重新解锁 | P | P | [discover_with_names_layout](../../Source/Families/shinki-emu-luca/src/ui/title.rs#L390) | A1 的固定路由为 Start、SaveLoad、Options、Manual、Exit。未见随周目扩展的菜单表。PE 中有其他服务名，不能由此确定开锁时序。 |
| UI02.e | 标题退出与系统退出 | P | P | [confirm_system_menu_action](../../Source/Families/shinki-emu-luca/src/session.rs#L4975) | 系统菜单经确认后累计退出计数并关闭面板。A1 标题 Exit 只累计计数。未识别到通知宿主退出的实现。 |
| UI02.f | 标题画面选择框与方向键 | P | P | [draw_title_animated_with_snow](../../Source/Families/shinki-emu-luca/src/ui/title.rs#L1282) | 左右移动、点选与初始选择有实现。横向箭头仍有固定坐标，布局、命中矩形和锁定项未从原机确认。 |

## UI03 启动变量、脚本和原生调度

| ID | 状态或入口 | A0 | A1 | 代码 | 证据和缺口 |
|---|---|---|---|---|---|
| UI03.a | 开局入口 | P | P | [select_boot_entry](../../Source/Families/shinki-emu-luca/src/discovery.rs#L735) | 对脚本按名排序，再看启动标记和跨文件引用。PE 名称与结构支持 S6，但启动函数未确认。 |
| UI03.b | 独立声明表 | F | F | [start_game](../../Source/Families/shinki-emu-luca/src/session.rs#L3685) | S419、420、424、425 合计 675 条。普通场景入口无控制流边，启动代码没有按这些表名装载。不能把解析器存在计为已初始化。 |
| UI03.c | 序章、周目和存档 | U | P | [start_game](../../Source/Families/shinki-emu-luca/src/session.rs#L3685) | A1 只要存档集合非空就写入“已看序章”变量。S6 + 0xd6 的条件还检查开局与重启状态，+0x600 有单独写入。任意存档与序章已读是否等价仍缺证据。 |
| UI03.d | 启动询问 | F | P | [poll_host_task](../../Source/Families/shinki-emu-luca/src/session.rs#L3865) | T051 和 T025 是两个独立任务。T051 无处理，T025 在没有配置时选择集为空。A1 只补目标版本的选项和结果变量。 |
| UI03.e | 调用与返回 | P | P | [apply_outcome](../../Source/Families/shinki-emu-luca/src/vm/exec.rs#L1486) | S6 调用多个子程序，目标按 32 位字节偏移解码。未知函数条件丢边，默认无需等待任务结果。返回帧的辅助字和空栈顺行仍待核。 |
| UI03.f | 原生调用未决 | F | F | [parse_action](../../Source/Families/shinki-emu-luca/src/vm/exec.rs#L1774) | 源代码让未决的判断顺行。A0 另要求 EQU 表达式尾部带偏移。A1 仅覆盖顶层随机数，不能补齐 61 个其余名字。 |
| UI03.g | 未实现任务 | F | F | [poll_vm](../../Source/Families/shinki-emu-luca/src/task.rs#L694) | 常规 Ignored 路径既不阻塞也不写变量。兼容配置、注册表丢失及调度报错返回路径不同。 |
| UI03.h | 脚本错误与正常结束 | P | P | [advance](../../Source/Families/shinki-emu-luca/src/session.rs#L4047) | 出错设置 script_done 并记录错误，END 同样停止脚本。无原生结局与 UI 转场依据，二者必须分开统计。 |

## UI04 语言、文字与字体

| ID | 状态或入口 | A0 | A1 | 代码 | 证据和缺口 |
|---|---|---|---|---|---|
| UI04.a | 语言选择与运行时切换 | P | P | [engine_defaults](../../Source/Families/shinki-emu-luca/src/config.rs#L732) | A1 绑定三语、系统语言和字体提示，非 Windows 默认语言仍依赖其他事实。语言切换会重新选择消息槽和 UI。 |
| UI04.b | 正文表达式和文本替换 | F | F | [substitute_variables](../../Source/Families/shinki-emu-luca/src/session.rs#L2644) | S423 标明 101、102、108、110 是字符串槽，但正文替换读取整数。共涉及三语 249 个占位。 |
| UI04.c | 说话人、断行、ruby、字宽 | P | P | [parse](../../Source/Families/shinki-emu-luca/src/text/layout.rs#L29) | 依据字体度量和自定义解析器换行。未闭合 ruby 居中、标点禁则、换页、字体替换和中英文一致性。 |
| UI04.d | 缺失字库 | P | P | [available_sizes](../../Source/Families/shinki-emu-luca/src/text/render.rs#L243) | 字体查找按度量目录与图集匹配。消息和选择无字体时走回退，不能算正常呈现。 |
| UI04.e | 空对白、语音、隐藏文字 | P | P | [consume](../../Source/Families/shinki-emu-luca/src/session.rs#L1611) | 155 条 MESSAGE 的三槽皆空。consume 隐藏窗口并确认，未验证是否需要保留语音、日志与等待。 |
| UI04.f | 条件标记 | P | P | [evaluate_condition](../../Source/Families/shinki-emu-luca/src/text/markup.rs#L83) | 文本条件解析遇到未决或错误均取 true，和脚本 IFN、IFY 的缺省分支策略不同。 |

## UI05 等待、推进与历史

| ID | 状态或入口 | A0 | A1 | 代码 | 证据和缺口 |
|---|---|---|---|---|---|
| UI05.a | 普通点击、跳过、自动 | P | P | [handle_input](../../Source/Families/shinki-emu-luca/src/session.rs#L2249) | 已区分揭示、暂停、确认及跳过，A1 还在跳过等待时直接结束全部场景补间。丢帧和多阶段过渡的规则未证。 |
| UI05.b | 已读和重复进入脚本 | P | P | [mark_seen](../../Source/Families/shinki-emu-luca/src/session.rs#L1463) | 读取键基于 VM 的脚本实例号与偏移。重入可能分配新的实例号，界面重置清空集合，未发现跨进程持久化同一已读键的路径。 |
| UI05.c | SE_WAIT | F | F | [step_core](../../Source/Families/shinki-emu-luca/src/vm/exec.rs#L819) | S11 + 0x28dc4 是 SE，+0x28dd0 是 SE_WAIT。观察到任意音效槽活跃才阻塞，阻塞后截止值为 u64::MAX 且不可跳过。step_core 没有以音频完成为条件解除这个等待。 |
| UI05.d | 效果声状态采样 | P | P | [flush_audio](../../Source/Families/shinki-emu-luca/src/session.rs#L4306) | se_active 在执行批次前取值，批次后才消费并提交音频。可能读不到本批次刚发出的 SE，槽位也未随播放自然结束而回收。 |
| UI05.e | WAIT_COUNT | F | F | [prepare_one](../../Source/Families/shinki-emu-luca/src/vm/exec.rs#L948) | S244 + 0x1ceb6 与 S245 + 0x19bcc 都使用非零计数。默认启用时置入无限截止时间。可被显式跳过，未找到计数到期自动恢复链。 |
| UI05.f | 空等待与负值 | P | P | [parse_wait](../../Source/Families/shinki-emu-luca/src/vm/exec.rs#L1689) | 7,206 条空体 WAIT，19 条负时长。A1 将部分空体等待绑定转场截止值，未同时证明音频、动画及 UI 依赖的优先级。 |
| UI05.g | 日志与回听 | P | P | [handle_backlog_input](../../Source/Families/shinki-emu-luca/src/session.rs#L2122) | 有记录、滚动、关闭与单句回听。原生日志边界、恢复阅读状态、历史持久化和语音自然完结尚未对应。 |

## UI06 选择、地图和操作

| ID | 状态或入口 | A0 | A1 | 代码 | 证据和缺口 |
|---|---|---|---|---|---|
| UI06.a | 常规三语选择 | F | P | [localized](../../Source/Families/shinki-emu-luca/src/text/select.rs#L172) | A0 永远读首槽，A1 在数量对齐时取当前语言，并保留源序位。数量匹配只能证明分段结构。 |
| UI06.b | 隐藏、取消与回写 | P | P | [commit](../../Source/Families/shinki-emu-luca/src/text/select.rs#L273) | 菜单保留原选择序位并以零基数字写回。隐藏项、取消后返回状态、指针点击与键盘焦点需单独核验。 |
| UI06.c | 缺字体选择 | F | F | [consume](../../Source/Families/shinki-emu-luca/src/session.rs#L1611) | 无字体时自动写入 0 并确认。这会在无用户选择时决定剧情，静态图没有把此分支当成真实选择。 |
| UI06.d | 地图 | F | F | [dispatch_new](../../Source/Families/shinki-emu-luca/src/task.rs#L733) | S281 中 T053 共 27 处。结果变量 6049 后有 584 个直接比较，常规分派未提供选择或新值。 |
| UI06.e | 图形对话 | F | F | [poll_vm](../../Source/Families/shinki-emu-luca/src/task.rs#L694) | S11 + 0x2979e 的 T009 带结果字 6001，+0x297b8 判断该变量。忽略任务后可能使用之前 SELECT 的值。 |
| UI06.f | 消息控制条 | P | P | [discover_with_names](../../Source/Families/shinki-emu-luca/src/ui/hud.rs#L1239) | A0 旧条仅用于显示且受跳转配置限制。A1 从版本数据分配四个角色。逐列状态、触控与是否受跳转设置限制尚未证。 |
| UI06.g | 坐标和窗口状态 | P | P | [validate_event](../../Source/Families/shinki-emu-luca/src/session.rs#L8354) | 输入含窗口、焦点和暂停信息。缩放、边缘点击、失焦时按键释放、触摸手势和重复事件顺序均未证明。 |

## UI07 存读档和全局进度

| ID | 状态或入口 | A0 | A1 | 代码 | 证据和缺口 |
|---|---|---|---|---|---|
| UI07.a | 目录和只读来源 | P | P | [load_with_sources](../../Source/Families/shinki-emu-luca/src/save/manager.rs#L157) | 按宿主、显式根和外部源选择路径。目录扫描合并、冲突覆盖与原生优先级仍不确定。 |
| UI07.b | 存档格式 | P | P | [encode_native_body_with_tables](../../Source/Families/shinki-emu-luca/src/save/native.rs#L562) | 容器形状、元数据、缩略图和脚本位置有实现，部分原生字段保持不透明或写默认值。不能由外壳一致推断可原机互读。 |
| UI07.c | 标题读档 | F | F | [start_game](../../Source/Families/shinki-emu-luca/src/session.rs#L3685) | 无 VM 时挂起状态，start_game 中恢复失败会先累计错误，随后重置整个 outcomes。调用处可能已记录 loaded。 |
| UI07.d | 游戏中读档 | F | F | [perform_load_slot_inner](../../Source/Families/shinki-emu-luca/src/session.rs#L5912) | 已有 VM 直接 restore_snapshot 并清空 events，但没有同时清零 processed_events 和旧的界面等待。旧游标超过新队列长度时，consume 对切片取值可能失败。 |
| UI07.e | 恢复失败 | F | F | [restore_snapshot](../../Source/Families/shinki-emu-luca/src/vm/exec.rs#L755) | restore_snapshot 在解析目标脚本、验证 PC 和恢复返回栈之前就替换状态。错误返回不能保证原状态不变。 |
| UI07.f | 快照完整性 | P | P | [snapshot](../../Source/Families/shinki-emu-luca/src/scene/layer.rs#L420) | SceneSnapshot 保存图层、滚动和位移，不保存当前组表、补间、转场、电影播放头或音频。待处理任务和挂起等待也会清空。 |
| UI07.g | 手动、自动、快速槽 | P | P | [route_system_menu_action](../../Source/Families/shinki-emu-luca/src/session.rs#L5009) | 有保存和确认分支。QuickSave 路由按请求累计，不能把请求计数当成写入成功。原生编号、覆盖冲突和自动存档触发条件未证。 |
| UI07.h | 删档与清除 | P | P | [clear_all](../../Source/Families/shinki-emu-luca/src/save/manager.rs#L738) | 存在只读检查及删除、清除分支。对话框取消、部分文件失败后的回滚、共享存档优先级未证明。 |

## UI08 场景、效果、媒体

| ID | 状态或入口 | A0 | A1 | 代码 | 证据和缺口 |
|---|---|---|---|---|---|
| UI08.a | 静图查找与表情组合 | P | P | [image_class](../../Source/Families/shinki-emu-luca/src/profile.rs#L1348) | UI、脚本图像和图集分域。组合依据头部和资源关系，不能确认所有父层、锚点和遮挡。 |
| UI08.b | 场景动画 | F | P | [find_visual](../../Source/Families/shinki-emu-luca/src/profile.rs#L1252) | 207 处加载引用 MVT。A0 图像解析只接受 CZ，A1 按字编号维护动画，复用与混合规则见资源页。 |
| UI08.c | 色彩与遮罩 | F | F | [composite_layer](../../Source/Families/shinki-emu-luca/src/scene/canvas.rs#L345) | 负组裁剪全部被忽略。旧照片颜色表无映射，MASK 字段不进合成。着色器证据见资源页。 |
| UI08.d | 补间与动画 | F | F | [apply_tween_value](../../Source/Families/shinki-emu-luca/src/scene/layer.rs#L617) | 预设移动应用分支为空，卷轴值没有绘制读取点，负组位移存在独立表。时长、曲线与组变换未闭合。 |
| UI08.e | 转场 | P | P | [mix](../../Source/Families/shinki-emu-luca/src/scene/presentation.rs#L61) | A0 没有跨场景混合，A1 有场景缓存与交叉淡变，但只按固定权重采样遮罩，未复现全部 shader 路径。 |
| UI08.f | 普通电影 | F | F | [resolve](../../Source/Families/shinki-emu-luca/src/scene/movie.rs#L225) | 一处无目标纹理，未见全屏消费。SDK 视频包按批保留最后一帧，PTS 与音轨未闭合。 |
| UI08.g | 声音资源域 | F | F | [audio_location_for](../../Source/Families/shinki-emu-luca/src/profile.rs#L1138) | A0 的 40 个交叠编号会争用资源。A1 按类别过滤，同一版本又出现两处跨域 SE 漏取。 |
| UI08.h | 循环、淡变与声道 | P | P | [apply_volume](../../Source/Families/shinki-emu-luca/src/audio/mixer.rs#L423) | A1 增加注释循环区、效果声淡变和 24 槽音量。半精度增益、起止点、VOLUME 时长单位、自然释放与同步仍未证。 |
| UI08.i | 空设备与真实输出 | P | P | [worker_main](../../Source/Families/shinki-emu-luca/src/audio/output.rs#L452) | 可见显式 Null 分支、解码器、混音器及 PCM 写入调用。未检查设备行为，不能证明可听、无爆音和音画同步。 |

## UI09 系统、画廊与附加模式

| ID | 状态或入口 | A0 | A1 | 代码 | 证据和缺口 |
|---|---|---|---|---|---|
| UI09.a | 设置 | P | P | [apply_live_config](../../Source/Families/shinki-emu-luca/src/session.rs#L4763) | 有应用、取消、恢复默认、配置写入。全局设置与游戏内状态双向映射、重启与异常写入未证。 |
| UI09.b | 系统菜单 | P | P | [route_system_menu_action](../../Source/Families/shinki-emu-luca/src/session.rs#L5009) | 保存、加载、快速槽、设置、标题和退出按动作分派。原生菜单级别、锁定项和确认时机未全部确认。 |
| UI09.c | 画廊解锁 | P | P | [item_unlocked](../../Source/Families/shinki-emu-luca/src/ui/gallery.rs#L247) | SETCGFLAG 写 VM 集合，画廊按 SystemDataStore 查询。未见两者在推进时统一提交的完整通路。 |
| UI09.d | 音乐、语音收藏 | P | P | [discover_with_names](../../Source/Families/shinki-emu-luca/src/ui/voice_music.rs#L468) | 列表与收藏逻辑存在。SETBGMFLAG 到鉴赏解锁、标题入口、保存与跨周目恢复未闭合。 |
| UI09.e | 说明、语言与回标题 | P | P | [return_to_title](../../Source/Families/shinki-emu-luca/src/session.rs#L5255) | 有独立分支和局部 UI 重载。切换后弹层、标题动效、输入队列与音频清理未完全核对。 |
| UI09.f | 记录、成就与回放 | U | U | [poll_vm](../../Source/Families/shinki-emu-luca/src/task.rs#L694) | T024 在入口图 161 处，Trophy 在入口图 12 处，RecordList 另见原生名。没有从达成条件到展示与持久化的闭环。 |

## UI10 路线、周目与特殊玩法

| ID | 状态或入口 | A0 | A1 | 代码 | 证据和缺口 |
|---|---|---|---|---|---|
| UI10.a | 球赛和搭档 | U | U | [atom](../../Source/Families/shinki-emu-luca/src/vm/state.rs#L2380) | T010、T056 至 T061 及多项查询无完整处理。未决的条件会损失两个选择点，详见控制流。 |
| UI10.b | 捕获、对战与排名 | U | U | [poll_vm](../../Source/Families/shinki-emu-luca/src/task.rs#L694) | 依赖多任务与日文原生查询。投饵结果变量 6061 有条件读点，未见任务完成后的状态提供者。 |
| UI10.c | 日常、地点及好感分支 | P | P | [parse_action](../../Source/Families/shinki-emu-luca/src/vm/exec.rs#L1774) | 入口图含脚本层的计数与分流，但地图和多个原生条件无结果，不能宣称任何一条路线已还原。 |
| UI10.d | END 和周目 | U | U | [apply_outcome](../../Source/Families/shinki-emu-luca/src/vm/exec.rs#L1486) | 17 个入口终止候选经返回约束缩为 9 个。缺少终局事件、记录、标题变化与全局状态联合证据。 |
| UI10.e | 职员表、专属文字及粒子 | U | U | [dispatch_new](../../Source/Families/shinki-emu-luca/src/task.rs#L733) | 任务表有独立名字，多个任务带不同参数。未恢复开始、更新、停止和取消的时序。 |

## UI11 生命周期、错误与宿主边界

| ID | 状态或入口 | A0 | A1 | 代码 | 证据和缺口 |
|---|---|---|---|---|---|
| UI11.a | 查询与扩展 | P | P | [shinki_emu_query](../../Source/Families/shinki-emu-luca/src/native.rs#L74) | 入口只校验请求版本并交还静态表。A1 改用协商查询。扩展缺失、版本不合及空指针路径可读，平台装载状态未知。 |
| UI11.b | 暂停和恢复 | P | P | [control](../../Source/Families/shinki-emu-luca/src/session.rs#L8437) | 泵与音频会设暂停标志。单调时钟和既有截止时间没有统一补偿，恢复后等待可能跨过暂停时长。 |
| UI11.c | 失焦与取消 | P | P | [cancel](../../Source/Families/shinki-emu-luca/src/session.rs#L8596) | 焦点参与输入过滤。启动存在分段取消检查，解码中断、长文件操作和关闭期间并发回调仍需界定。 |
| UI11.d | 帧租约和分辨率 | P | P | [frame](../../Source/Families/shinki-emu-luca/src/session.rs#L8491) | 帧标识与缓冲租约有实现。缩放切换时旧租约、首帧取消、过期标识与宿主重入需逐项核查。 |
| UI11.e | 关闭与重复打开 | P | P | [close](../../Source/Families/shinki-emu-luca/src/session.rs#L8579) | 关闭时排空音频、落盘配置并释放资源。全局句柄、静态配置和设备工作线程在同进程换游戏时尚未完整证明隔离。 |
| UI11.f | 诊断可见性 | P | P | [diagnostics](../../Source/Families/shinki-emu-luca/src/session.rs#L7929) | 脚本错误、未知调用和资源缺口主要在内部计数。源码另存在错误状态被重置和静默跳过的路径。不能把零错误计数视作完整行为。 |

## CZ01 独立资源样本

| ID | 状态或入口 | A0 | A1 | 代码 | 证据和缺口 |
|---|---|---|---|---|---|
| CZ01.a | 外部 CZ2 原始块与压缩块 | P | P | [decode_bit_codes](../../Source/Families/shinki-emu-luca/src/cz/decode.rs#L417) | B 只提供数据布局。A1 含可选比较测试，本次未执行。无同版 PE、脚本、显示或运行时证据。 |

## 读档分支的静态反例

从标题读档会先放入 pending_load，随后 start_game 重建界面。恢复目标或调用栈失败时，赋给 outcomes 的错误可能被同一函数尾部的默认值覆盖。perform_load_slot_inner 在延迟恢复之前已经累计 loaded 和 restored。

剧情中读档走另一条路径。[restore_snapshot](../../Source/Families/shinki-emu-luca/src/vm/exec.rs#L755) 清空 events、trace、挂起状态和任务。[close_save_load](../../Source/Families/shinki-emu-luca/src/session.rs#L5548) 只关存读档界面并释放管理器，没有将旧消息、等待、日志和 processed_events 同步到新 VM。[consume](../../Source/Families/shinki-emu-luca/src/session.rs#L1611) 再以旧游标截取新队列。若旧游标大于新队列长度，切片不能成立，若它在新队列内但非零，也可能漏读前段。A0 与 A1 都有这条路径。这里只列状态不变量冲突，不声称已复现。

另有独立的错误路径。restore_snapshot 先替换现有变量和场景，再读目标脚本并核验偏移，restore_return_stack 还可能单独失败。因此“加载被拒绝”与“原状态保持不变”也必须分别审计。

## 等待机制的边界

S11 + 0x28dc4 之后紧接 S11 + 0x28dd0。[scan_wait_frame](../../Source/Families/shinki-emu-luca/src/vm/state.rs#L316) 检查全局 se_active，未绑定该操作数布局中的特定声道。[step_core](../../Source/Families/shinki-emu-luca/src/vm/exec.rs#L819) 恢复等待时比较当前时间与截止值。若进入不可跳过的无限等待，单纯让声源结束不会改变此前保存的截止值。相反，若同批 SE 尚未在 flush_audio 提交，检查可能过早通过。这里只证明两种风险，实际入口状态未作动态判断。

S244 + 0x1ceb6 和 S245 + 0x19bcc 是另外两条 WAIT_COUNT。它们与 SE_WAIT 的区别在于可显式跳过。[now_micros](../../Source/Families/shinki-emu-luca/src/script/report.rs#L31) 返回最大时间值，用这种离线报告无法确认正常时钟下的恢复行为。

## 静态证据登记

| 记录 | 样本 | 依据 | 结果 | 适用边界 |
|---|---|---|---|---|
| ST01 | A | 文件身份、IDA 字符串、静态指针序列 | 一致 | 只认版本、数据位置和名字 |
| ST02 | A | 脚本索引、长度链和跳转目标 | 未发现悬空边 | 不涉及变量结果与执行顺序 |
| ST03 | A | 两种图求解对比 | 三个约束集合逐地址相同 | 共享同一解码器，解码误差仍可能影响双方 |
| ST04 | A | 条件丢边与模板跳过 | 静态反例 | 不推断必经路线 |
| ST05 | A | PE 着色器与 CPU 合成 | 有明确差距 | 不声称像素差或触发概率 |
| ST06 | A | 读档、等待与界面状态 | 状态不变量未闭合 | 未重放 |
| ST07 | B、C、D | 独立格式资料及两个外部指令表 | 只作格式比较 | 不纳入执行或原机等价评估 |
| ST08 | A | Manager 与核心源码契约 | A0 不匹配，A1 声明已对齐 | 未进行本轮动态装载和包验收 |

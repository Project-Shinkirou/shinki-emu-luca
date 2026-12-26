# 资源域、媒体与着色器

这里按索引边界、头部标识、资源号与源码消费端审计。不解码画面或声音，不播放媒体，也不以已有图片推断像素一致。磁盘包的每个非空条目只读短前缀，音乐包最多读 1,536 字节。资源号分域，表中的起始值不能跨域当作唯一键。

## 资源清点

34 个磁盘 PAK，56,405 个槽。44,861 个 Ogg、10,986 个 CZ、88 个 MVT、469 个其他或专用结构、1 个空槽。索引未发现越过文件尾的非空范围。其他结构包括脚本、参数、字体度量，不能把它们当成解析错误。另有两个内嵌 PAK 和 12 个独立 WebM。磁盘统计不包含两个内嵌包。

| 磁盘包 | 首ID | 槽数 | 块字节 | 前缀统计 |
|---|---|---|---|---|
| PARAM | 990 | 6 | 4 | other×6 |
| SCRIPT | 1 | 427 | 4 | other×427 |
| SYSSE | 1 | 41 | 2048 | Ogg×40、empty×1 |
| FONT_GOTHIC1 | 100 | 17 | 2048 | CZ2×17 |
| FONT_GOTHIC2 | 200 | 17 | 2048 | CZ2×17 |
| FONT_GOTHIC3 | 300 | 17 | 2048 | CZ2×17 |
| FONT_MINCHO | 400 | 17 | 2048 | CZ2×17 |
| FONT_MODERN | 500 | 17 | 2048 | CZ2×17 |
| FONT_PATCH_GOTHIC1 | 2,600 | 3 | 2048 | CZ2×3 |
| FONT_PATCH_GOTHIC2 | 2,700 | 3 | 2048 | CZ2×3 |
| FONT_PATCH_GOTHIC3 | 2,800 | 3 | 2048 | CZ2×3 |
| FONT_PATCH_MINCHO | 2,900 | 3 | 2048 | CZ2×3 |
| FONT_PATCH_MODERN | 3,000 | 3 | 2048 | CZ2×3 |
| FONT_PATCH__INFO | 2,500 | 3 | 2048 | other×3 |
| FONT__INFO | 0 | 17 | 2048 | other×17 |
| FONTZC_GOTHIC1 | 1,100 | 13 | 2048 | CZ2×13 |
| FONTZC_GOTHIC2 | 1,200 | 13 | 2048 | CZ2×13 |
| FONTZC_MINCHO | 1,300 | 13 | 2048 | CZ2×13 |
| FONTZC__INFO | 1,000 | 13 | 2048 | other×13 |
| BGCG | 1 | 522 | 2048 | CZ4×522 |
| BGMOVIE | 701 | 88 | 2048 | MVT×88 |
| CHARCG | 10,001 | 6,045 | 2048 | CZ4×6045 |
| EVENTCG | 1,001 | 856 | 2048 | CZ4×856 |
| MANUAL | 64,500 | 172 | 2048 | CZ1×172 |
| MANUAL_DECK | 62,000 | 157 | 2048 | CZ1×157 |
| MOVCG | 18,001 | 308 | 2048 | CZ0×308 |
| OTHCG | 25,001 | 2,127 | 2048 | CZ0×28、CZ1×1、CZ3×2098 |
| PARTS | 64,000 | 436 | 2048 | CZ1×433、other×3 |
| SYSCG | 60,001 | 109 | 2048 | CZ0×9、CZ1×63、CZ3×6、CZ4×31 |
| SYSCG2 | 63,000 | 118 | 2048 | CZ1×118 |
| MUSIC | 100,001 | 76 | 2048 | Ogg×76 |
| SE | 200,001 | 851 | 2048 | Ogg×851 |
| VOICE | 1 | 43,859 | 2048 | Ogg×43859 |
| VOICE1 | 55,001 | 35 | 2048 | Ogg×35 |

PE 的 .rsrc 中，0x141d11040 指向 118 项着色器及布局资料，0x141d57840 指向 14 项界面组件，后者与磁盘 PARTS 的资源域重叠。[open_with_options](../../Source/Families/shinki-emu-luca/src/profile.rs#L669) 先装内嵌包，再按路径和补丁优先级登记磁盘包。[locate](../../Source/Families/shinki-emu-luca/src/profile.rs#L1614) 的同名覆盖、数字图像号与音频号是不同的解析路径。不能用一类查找成功来证明其他两类。

## 脚本引用检查

| 引用类别 | 全包记录 | 入口记录 |
|---|---|---|
| IMAGELOAD.CZ0 | 349 | 347 |
| IMAGELOAD.CZ3 | 118 | 118 |
| IMAGELOAD.CZ4 | 19239 | 19211 |
| IMAGELOAD.MVT | 207 | 207 |
| IMAGELOAD.movie-target | 948 | 946 |
| IMAGEUPDATE.CZ3 | 12 | 12 |
| IMAGEUPDATE.CZ4 | 24607 | 24595 |
| IMAGEUPDATE.movie-target | 80 | 80 |
| IMAGEUPDATE.unresolved | 1 | 1 |
| effect | 2392 | 2326 |
| effect-in-voice | 2 | 2 |
| music | 1992 | 1991 |
| voice | 42527 | 41284 |
| voice-or-effect | 44 | 43 |

IMAGELOAD 的 20,861 条引用定位到磁盘图像、动画或保留电影面。207 个动画引用涉及 27 个不同 MVT。IMAGEUPDATE 中 S386+0x194c8 使用 65002，磁盘图像域没有它，内嵌组件与九个带目标的 MOVIE 也未提供这个值。保留“来源待查”，不能断言游戏缺文件。另有 948 个加载和 80 个更新引用 65000、65001，这些是动态面候选，不能仅凭常量认定有像素供应。

所有 1,992 个非零 BGM 引用有音乐条目。2,394 个非零 SE 中，2,392 个在 SE 域，余下两条为 S99+0xc96 的 6164 与 S99+0x17e0 的 6175。二者均有 VOICE 条目。A1 的 [audio_location_for](../../Source/Families/shinki-emu-luca/src/profile.rs#L1138) 对指定类别只额外接受 Other，VOICE 不在 SE 候选中。此处可静态证明资源解析回退，但不能由此确定原机最终混音总线。

全包 42,571 条带语音号的 MESSAGE 都有语音条目。SYSSE 和 VOICE 的 40 个非空编号重合，涉及 44 条 MESSAGE，入口图内 43 条。A0 从首个匹配编号且前缀为 Ogg 的包取音频，存在类别混淆。A1 显式按 Voice 取值，仍须单列上面的跨域 SE 两条。

## 音频与视频路径

- 音频头均为 48 kHz。按头部统计，音乐 75 个双声道及 1 个单声道，VOICE 43,858 个单声道和 1 个双声道，VOICE1 有 35 个单声道，SE 为 568 个双声道、283 个单声道，SYSSE 为 38 个双声道、2 个单声道。A1 读到 59 个带 LOOPSTART 的音乐前缀，其中 14 个 LOOPEND 为负一。代码把其他结束点按包含最后一帧换算，原版端点与重采样规则尚未证实。
- 12 个独立影片的前 4 KiB 都能匹配 VP9 标识，其中 9 个还能匹配 Vorbis。其余三项只能说前缀未命中。[poll](../../Source/Families/shinki-emu-luca/src/scene/movie.rs#L54) 与同文件的 SDK 包分派只保留视频，不提交音轨。普通 MOVIE 有 10 处，9 个四字节尾带目标，1 个一字节尾无目标。后者在 S244+0x1ce88，MoviePlayer::resolve 只在目标为 Some(当前纹理) 时提供画面，未见独立全屏回退。
- MVT 头部第 23 字节的取值 0、1、2 分别出现 61、2、25 次。A1 的 [unpack](../../Source/Families/shinki-emu-luca/src/scene/animated.rs#L70) 按原图、横向和纵向拆分，另以第 22 字节推测循环。按资源号共享播放进度，跨层复用、重入、暂停和存档恢复没有原生对应。普通 MOVIE、标题电影与场景 MVT 使用不同计时路径。

## IDA 静态着色器证据

按内嵌包索引定位 DXBC 后只读反汇编，未装载游戏代码、执行着色器或拷贝着色器进核心。表中描述算术结构。PE 中存在某条路径不证明当前场景一定调用了它。

| PE地址 | 资源角色 | 静态结构 | A1 | 对照 |
|---|---|---|---|---|
| 0x141d16840 / 0x141d18040 | mask1 / maskRev1 | 遮罩取透明通道，宽度参数参与阈值与饱和 | P | A1 的 mix 取第一颜色通道，宽度固定。某些资源两通道相同也不能推广。 |
| 0x141d17040 / 0x141d18840 | mask2 / maskRev2 | 遮罩权重再经过余弦曲线 | P | A1 未见此曲线。不能直接按 WIPE 样式序号指定着色器。 |
| 0x141d17840 / 0x141d19040 | mask3 / maskRev3 | 阈值比较或反向，存在硬切分支 | P | A1 统一软边，原生选择条件未恢复。 |
| 0x141d23840 | texture_0_colorlevel | 源色乘数和第二组颜色之间存在混合项 | P | CPU 仅逐通道乘色。单条脚本尚不能解出所有分量。 |
| 0x141d29040 | texture_0_sepia | 亮度加权后使用色彩、偏移和伽马三个常量组，再按强度混合 | F | A0 与 A1 使用固定三通道矩阵，未消费 SEPIA_COLOR。 |
| 0x141d56840 | yuvtoalpha | 横向分离遮罩和色彩，两个采样点相距半幅 | P | A1 使用已转换成 RGBA 的左半幅红通道，色域和量化不保证相同。 |
| 0x141d57040 | yuvtoalpha_v | 纵向分离遮罩和色彩，两个采样点相距半高 | P | A1 取上半遮罩与下半颜色。布局有静态支撑，尚无标志值到着色器的调用证据。 |

另见 [mix](../../Source/Families/shinki-emu-luca/src/scene/presentation.rs#L61)、[composite_layer](../../Source/Families/shinki-emu-luca/src/scene/canvas.rs#L345) 和 [apply_sepia](../../Source/Families/shinki-emu-luca/src/scene/mod.rs#L1013)。A1 的遮罩宽度、逆向条件、颜色空间、插值、动画循环和缩放均应继续保留为假设。

## 字体与窗口

磁盘有基础字体、补丁与简中三个度量域。程序可读字库、度量与窗口图层，但没有证明字体优先级、缺字、ruby、标点悬挂、逐字时序与阴影顺序等价。_varstrname 把 101、102、108、110 指向字符串槽，三语 MESSAGE 中相应占位分别出现 18、18、18、195 次。[substitute_variables](../../Source/Families/shinki-emu-luca/src/session.rs#L2644) 一律按整数取值。249 次是文本槽内的占位次数，不等于 249 个不同对话框。

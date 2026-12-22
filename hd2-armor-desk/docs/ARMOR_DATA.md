# 护甲资料

## 本地外观预览

在程序旁的 `workspace/armor_images` 文件夹放入自己截取或获准使用的 PNG、JPEG、WebP 图片，每件装备放一张。将装备键里的冒号改成短横线，例如 FS-55 的 `armor:0xD3461392` 对应 `armor-0xD3461392.png`。重开程序，点击装备行缩略图查看大图。头盔使用 `helmet-` 前缀。

图片只从本机读取，不下载、不上传。[数据源的许可](https://github.com/DionathaGoulart/Helldivers-api/blob/a59d26e4b7a8e32afc4f03e87a9103bf5ad007cb/LICENSE) 明确排除游戏图片，因此发行包不附带游戏美术资源。

## 重量（2026-12-22 核对）

按 [Helldivers 中文 Wiki 盔甲导航表，修订 18814](https://helldivers.wiki.gg/zh/wiki/Armor_Passives?oldid=18814) 的轻型、中型和重型列表，逐项核对目录中的中英文型号和装备键。另查 [KDM-73](https://helldivers.wiki.gg/wiki/KDM-73_Dragoon)、[KDM-763](https://helldivers.wiki.gg/wiki/KDM-763_Pacesetter) 和 [BFM-77](https://helldivers.wiki.gg/wiki/BFM-77_Reformer)。保留原有 PS-01、PS-26 数据。资料版本为网页修订和核对日期，不代表游戏内实测。

132 件中有 34 件轻甲、53 件中甲、30 件重甲。未找到独立资料的 14 件特殊变体和 B-16 保持未知，选择“不限重量”可查看。B-01 战术 2、3、4 与标准型号共用英文别名，缺少各自的重量和属性依据，不套用标准型号数据。运行时只按目录字段筛选，不依赖装备名称或被动推断。

被动译名参考同一修订的中文 Wiki（[CC BY-SA 4.0](https://creativecommons.org/licenses/by-sa/4.0/)）；Personal Shield 沿用目录中的“个人护盾”。

## 面板属性

117 件装备有面板资料。上游将其中 12 项标记为可能过时（包括 AD-26），不能视为同一游戏版本的实测值。

`crates/app/assets/armor_stats.json` 是独立的非商业资料表，依据 [Dionatha Goulart 的 Helldivers 2 Data API，2026-12-22.cce9772b](https://github.com/DionathaGoulart/Helldivers-api/blob/a59d26e4b7a8e32afc4f03e87a9103bf5ad007cb/data/v1/armors.json) 整理，原始资料来自 [The Helldivers Wiki 及其编辑者](https://helldivers.wiki.gg/wiki/Armor)。此数据表按 [CC BY-NC-SA 4.0](https://creativecommons.org/licenses/by-nc-sa/4.0/) 共享，区别于程序代码的 MIT 许可。再分发含本表的版本请保留署名和许可。

按英文全名和重量核对后转为装备键，仅取 `[armorRating, speed, staminaRegen]`。采用资料中的面板值（例如 B-01 评级 150 已含额外垫料），不再另加被动或头部效果。资料版本不是游戏补丁号，个别条目可能滞后，未核实的变体不复用标准型号数值。

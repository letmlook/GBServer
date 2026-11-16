# JT/T 808 测试帧

这些固定帧使用虚构终端标识，不含真实凭据。旧版帧由仓库中的 Python 终端模拟器按 2013 式六字节 BCD 消息头生成；2019 样本按照 [JT/T 808—2019 第 4.4.3 节表 2](https://www.g-sky.cn/upload/newBackstage/downloadCenter/2024/12/10/20241210165626A001_0JT-T808-2019%E4%B8%AD%E5%8D%8E%E4%BA%BA%E6%B0%91%E5%85%B1%E5%92%8C%E5%9B%BD%E4%BA%A4%E9%80%9A%E8%BF%90%E8%BE%93%E8%A1%8C%E4%B8%9A%E6%A0%87%E5%87%86.pdf) 独立构造。

- `heartbeat.bin`：空消息体心跳帧。
- `heartbeat-2019.bin`：版本标志为 1、版本号 1、十字节 BCD 终端号、流水号 `0x007e` 的空心跳，包含转义字节。当前平台尚不支持版本化头，此帧用于记录已知拒绝行为，不是 2019 支持证明。
- `escaped.bin`：包含 `7e`、`7d` 的转义帧；消息体仅用于测试帧边界，不代表有效位置数据。
- `bad-length.bin`：校验码正确，但消息体属性声明长度与实际长度不一致。
- `bad-checksum.bin`：内容完整但校验码错误。

执行 `cargo test --locked --test jt808_wire_fixtures` 验证平台接收解析器，并验证坏帧之后的有效帧仍可处理；也检查不能把带版本标志或加密标志的帧误当作旧版明文。

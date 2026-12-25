# 混合业务词与分词检查

- M1 `user_terms` 增加汉字与 ASCII 字母或数字混合的词条，至少一个汉字，2–13 个字符。ASCII 忽略大小写，规范化重复报错。拉丁字母或数字开头、结尾的一侧不能紧邻 ASCII 字母、数字或下划线。保留最左最长和原始偏移。混合词表标记 v2，纯汉字仍用 v1。
- M2 `scripts/import_terms.sql` 通过 DuckDB 原生聚合把 `business_terms(term VARCHAR)` 导入变量 `tv_terms`，空表、NULL、空项、逗号报错，失败时清空旧变量。`user_terms := getvariable('tv_terms')` 建索引，沿用词数、字节、重复校验，后续改表不影响已建索引。
- M3 `tantivy_index_tokens(name,text)` 表函数返回 `ordinal BIGINT, token VARCHAR`，从 1 编号，按当前索引正文分词器处理文本。空文本无行，非法索引或 NULL 报错。验证多批、重载和中英文索引隔离。
- M4 固定本地 Wiki 版本，按文档内是否出现连续词串作参考，对比默认、定制和 exact 的返回集合。只输出聚合结果，不把字面一致率当成人工相关性。

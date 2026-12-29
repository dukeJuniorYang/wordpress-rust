# 数据库初始化目录

将 WordPress 样例 SQL 导出文件放到本目录后，MySQL 容器首次启动会自动执行。

- 文件应使用 `utf8mb4` 编码。
- 表前缀需与 `WP_TABLE_PREFIX` 一致，默认 `wp_`。
- 不要在 SQL 中硬编码应用数据库密码。
- 本目录脚本仅在容器首次初始化数据卷时执行；改动 `01-schema-and-data.sql`（新增表 / 种子行）后，需删除并重建数据卷才会重新导入，既有库不会自动迁移。
- 手动导入命令示例：

```powershell
docker exec -i wordpress-rust-db mysql -u wp_rust -p wordpress_rust < path/to/wordpress-sample.sql
```

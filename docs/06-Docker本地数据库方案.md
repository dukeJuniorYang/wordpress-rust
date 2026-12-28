# Docker 本地 WordPress 数据库方案

## 1. 目标

在本机通过 Docker 启动 MySQL 8.4 或 MariaDB 10.11 兼容数据库实例，供 Rust 项目完成真实库读取层与后台写层验收；不在本机安装 MySQL 服务，不把密码写入代码仓库。

## 2. 当前环境检查结果

> **当前落地状态（2026-12-27）**：Docker Desktop 已安装并运行，采用官方 **Docker VMM 后端**（EngineTypeWindows=docker-vmm，脱离 WSL2）；CLI 位于 `C:\Program Files\Docker\Docker\resources\bin`。MySQL 容器 `wordpress-rust-db`（镜像 `mysql:8.4.13`）已启动，库 `wordpress_rust`、前缀 `wp_`、3306 映射到本机；前台读取层真实库验收通过。以下记录为环境从缺失到就绪的完整排查与准备口径。

早期机器未检测到：

- `docker` 命令
- `docker compose` / `compose` 命令
- `mysql`、`mysqld`、`mariadb`、`mariadbd` 客户端或服务
- `3306`、`3307` 端口监听

因此第一步是安装并启动 Docker Desktop（Windows）或 Docker Engine；Docker 可用后再启动数据库容器。

## 3. 推荐组件

### 数据库引擎二选一

| 选项 | 镜像 | 适用说明 |
|---|---|---|
| MySQL 8.4 | `mysql:8.4` | WordPress 当前兼容线；优先使用 |
| MariaDB 10.11 | `mariadb:10.11` | LTS 兼容 MySQL 协议；若环境资源受限可选用 |

### 推荐固定参数

- 容器名：`wordpress-rust-db`
- 主机端口：`3306`；本机端口被占用时改为 `3307`
- 数据库名：`wordpress_rust`
- 数据库用户：`wp_rust`
- 表前缀：`wp_`
- 数据卷：`wordpress-rust-db-data`，避免容器删除后数据丢失
- 字符集：`utf8mb4`
- 排序规则：`utf8mb4_unicode_ci`

## 4. 安装 Docker 前置

### 4.1 Windows 安装 Docker Desktop

1. 从 Docker 官方下载 Docker Desktop Windows 安装包。
2. 安装后重启 Docker Desktop，确保 `docker version` 能返回 Client/Server 版本。
3. 启用 WSL 2 后端；如系统要求，按提示完成 WSL 更新。

### 4.2 验证 Docker

PowerShell 执行：

```powershell
docker version
docker compose version
```

两条命令均不报错后，再继续数据库容器。

## 5. 目录与文件约定

在项目根目录创建：

```text
docker/
  docker-compose.yml
  init/
    README.md
```

数据库凭据不写入 `docker-compose.yml`；Compose 文件从环境变量读取。真实密码只保存在本机 shell 环境变量、`.env`（加入 `.gitignore`）或凭据管理工具中。

## 6. Compose 配置方案

### 6.1 MySQL 8.4 版本

`docker/docker-compose.yml` 示例：

```yaml
services:
  db:
    image: mysql:8.4
    container_name: wordpress-rust-db
    restart: unless-stopped
    environment:
      MYSQL_ROOT_PASSWORD: ${DB_ROOT_PASSWORD:?set DB_ROOT_PASSWORD}
      MYSQL_DATABASE: ${DB_NAME:-wordpress_rust}
      MYSQL_USER: ${DB_USER:-wp_rust}
      MYSQL_PASSWORD: ${DB_PASSWORD:?set DB_PASSWORD}
    ports:
      - "${DB_PORT:-3306}:3306"
    volumes:
      - wordpress-rust-db-data:/var/lib/mysql
      - ./init:/docker-entrypoint-initdb.d
    command:
      --character-set-server=utf8mb4
      --collation-server=utf8mb4_unicode_ci
      --default-authentication-plugin=mysql_native_password

volumes:
  wordpress-rust-db-data:
```

### 6.2 MariaDB 10.11 备选

```yaml
services:
  db:
    image: mariadb:10.11
    container_name: wordpress-rust-db
    restart: unless-stopped
    environment:
      MARIADB_ROOT_PASSWORD: ${DB_ROOT_PASSWORD:?set DB_ROOT_PASSWORD}
      MARIADB_DATABASE: ${DB_NAME:-wordpress_rust}
      MARIADB_USER: ${DB_USER:-wp_rust}
      MARIADB_PASSWORD: ${DB_PASSWORD:?set DB_PASSWORD}
    ports:
      - "${DB_PORT:-3306}:3306"
    volumes:
      - wordpress-rust-db-data:/var/lib/mysql
      - ./init:/docker-entrypoint-initdb.d
    command:
      --character-set-server=utf8mb4
      --collation-server=utf8mb4_unicode_ci

volumes:
  wordpress-rust-db-data:
```

## 7. 环境变量配置

PowerShell 示例（密码不提交）：

```powershell
$env:DB_HOST = "127.0.0.1:3306"
$env:DB_NAME = "wordpress_rust"
$env:DB_USER = "wp_rust"
$env:DB_PASSWORD = "<本地数据库密码>"
$env:WP_TABLE_PREFIX = "wp_"
$env:DB_ROOT_PASSWORD = "<本地 root 密码>"
$env:DB_PORT = "3306"
```

如果使用 `.env`，文件应放在 `docker/.env`，并确认 `.gitignore` 已忽略该文件。

## 8. 启动数据库容器

在项目根目录执行：

```powershell
docker compose -f docker/docker-compose.yml up -d
```

查看日志：

```powershell
docker compose -f docker/docker-compose.yml logs -f db
```

等待初始化完成；MySQL/MariaDB 首次启动会创建库、用户和 `init/` 目录下的初始化脚本。

## 9. WordPress 样例数据导入

### 9.1 推荐方式

使用官方 WordPress 测试数据或已有 WP 导出的 SQL。可选择：

1. 全新 WP 测试库：先安装 WordPress，再导入测试内容；
2. 已有 SQL 导出：把 `.sql` 放到 `docker/init/`，由容器首次启动自动执行；
3. 手动导入：数据库容器启动后，用客户端把 SQL 导入 `wordpress_rust`。

### 9.2 手动导入示例

```powershell
docker exec -i wordpress-rust-db mysql -u wp_rust -p wordpress_rust < path/to/wordpress-sample.sql
```

执行后确认必需表存在：

- `wp_options`
- `wp_posts`
- `wp_users`
- `wp_terms`
- `wp_term_taxonomy`
- `wp_term_relationships`
- `wp_comments`
- `wp_postmeta`

## 10. 连接检查清单

数据库容器启动后，按顺序检查：

1. 容器状态：`docker ps --filter name=wordpress-rust-db`
2. 端口可达：`127.0.0.1:3306` 或 `127.0.0.1:3307`
3. 账号可登录：`wp_rust` 可访问 `wordpress_rust`
4. 表前缀与实际表一致
5. 必需表存在
6. Rust 程序读取站点选项、文章、作者、分类标签、评论、附件封面成功

## 11. Rust 项目接入顺序

| 顺序 | 任务 | 验收点 |
|---|---|---|
| 1 | #70 配置环境变量 | 主机、库名、账号、前缀、密码或连接串可用 |
| 2 | #71 连接池与表结构检查 | 容器可连接，必需表存在，账号有权限 |
| 3 | #72 站点选项验收 | home/siteurl、每页文章数、固定链接、评论配置、首页方式一致 |
| 4 | #73 文章/页面验收 | 列表分页、详情、前台过滤、字段一致 |
| 5 | #74 作者/分类/标签验收 | 归档与字段边界正确 |
| 6 | #75 评论/附件封面验收 | 评论、附件元数据、封面关联正确 |
| 7 | #76 数据分布基线 | 真实库统计写入对照表 |
| 8 | #77 回归与构建门禁 | `cargo test`、`cargo build` 通过 |
| 9 | #78 回填文档 | 记录实测结果和暂缓边界 |

## 12. 常见问题

### 12.1 端口被占用

把 `DB_PORT` 改为 `3307`，程序侧 `DB_HOST` 同步改为 `127.0.0.1:3307`。

### 12.2 表前缀不是 `wp_`

必须以实际 `wp-config.php` 中 `$table_prefix` 为准，设置 `WP_TABLE_PREFIX`；不能写死 `wp_posts`。

### 12.3 首次启动慢或导入失败

查看容器日志；确认挂载卷和初始化 SQL 编码为 `utf8mb4`。失败后删除本地数据卷重建，避免残留半初始化状态。

### 12.4 禁止事项

- 不在代码和 Markdown 中提交真实密码。
- 不用 SQLite 样例统计冒充真实库基线。
- 不把数据库 root 账号用于 Rust 程序。

## 13. 本地停止与清理

停止数据库：

```powershell
docker compose -f docker/docker-compose.yml stop
```

删除容器但保留数据卷：

```powershell
docker compose -f docker/docker-compose.yml down
```

删除数据卷（会清空本地数据库）：

```powershell
docker compose -f docker/docker-compose.yml down -v
```

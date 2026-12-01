# MariaDB 조회 도구

common-resource EC2 의 MariaDB 를 **이 PC 에서 AWS SSM 포트 포워딩으로** 읽기 전용 조회한다.
예전에는 EC2 안에 docker 로 띄운 mariadb/mcp 를 ALB(Bearer 헤더 규칙) 뒤에서 SSE 로 붙여 썼는데,
EC2 재부팅 등으로 SSE 연결이 끊기면 MCP 클라이언트를 완전히 다시 켜야 복구됐다. 이제 MCP 연결은
로컬(`http://localhost:8060/mcp`)이라 끊기지 않고, 터널이 죽어도 다음 호출이 새로 연다.
(mariadb/mcp 저장소도 2026-11-03 부로 deprecated.)

## 도구

| 도구 | 설명 |
|---|---|
| `mariadb_list_databases` | 읽기 전용 계정에 보이는 DB 목록 |
| `mariadb_list_tables(database)` | 테이블·뷰 목록(종류, 대략 행 수, 주석) |
| `mariadb_get_table_schema(database, table)` | 컬럼·인덱스·외래 키 |
| `mariadb_execute_sql(sql, database?, parameters?)` | 읽기 전용 문 1개 실행, `?` 자리표시자 |

- `sessionId`(project_init) 는 필요 없다.
- `mariadb_execute_sql` 은 `SELECT`·`SHOW`·`DESC`·`EXPLAIN`·`WITH` 1문만 받고, `START TRANSACTION READ ONLY` 안에서 실행한다.
  `LOAD_FILE()`·`INTO OUTFILE/DUMPFILE`·실행 주석(`/*! */`)은 거부한다. 진짜 보장은 읽기 전용 DB 계정이다.
- 결과는 `{columns, rows, rowCount, truncated}`. 최대 500행, 셀당 2000자, 바이너리는 `0x…` hex. 서버 쪽 `max_statement_time` 60초.

## 동작

1. DB 도구가 처음 불리면 빈 로컬 포트를 골라 `aws ssm start-session --document-name AWS-StartPortForwardingSessionToRemoteHost`
   (대상 `i-03f271b77ecd9f548` → `10.0.136.68:3306`)를 띄우고 `Waiting for connections` 가 나올 때까지 기다린다(보통 5~15초).
2. 호출마다 새 DB 연결을 열고 닫는다(풀 없음 — 터널이 바뀌어도 낡은 연결이 남지 않는다).
3. 연결이 I/O 오류·타임아웃으로 실패하면 터널을 닫고 새로 연 뒤 **한 번 재시도**한다(전부 읽기 전용이라 안전).
4. 10분간 호출이 없으면 터널을 닫고 `aws ssm terminate-session` 으로 세션도 정리한다(SSM 유휴 제한 20분보다 짧게).
   서버 종료 시에도 닫는다. Windows 에서는 `taskkill /T` 로 aws.exe 와 session-manager-plugin 을 함께 끈다.

대상 인스턴스 id·사설 IP·리전은 `src/config.rs` 상수(`MARIADB_SSM_*`, `MARIADB_REMOTE_*`)다. common-resource 를
새로 만들면 여기를 바꾼다. 터널이 인스턴스 자신의 사설 IP 로 붙으므로 MariaDB 에는 `10.0.136.68` 에서 온 접속으로 보인다
(now-hacked `deploy/db-tunnel.ps1` 과 같은 방식).

## 준비 (운영 이전 완료 후 1회)

1. **이 PC**: AWS CLI v2 + session-manager-plugin, `~/.aws` 자격 증명(`ssm:StartSession`·`ssm:TerminateSession` 권한).
   now-hacked 워커 터널이 되는 PC 면 이미 갖춰져 있다.
2. **DB 계정 (사람, root)** — 기존 MCP 컨테이너용 계정의 호스트를 터널 출처로 바꾼다(비밀번호·권한 유지):
   ```sql
   RENAME USER 'mcp_ro'@'172.18.0.0/255.255.0.0' TO 'mcp_ro'@'10.0.136.68';
   SHOW GRANTS FOR 'mcp_ro'@'10.0.136.68';   -- SELECT(+SHOW VIEW) 만 있는지 확인
   ```
3. **`.env`** (이 저장소 루트, `.env.example` 참고):
   ```
   MARIADB_USER=mcp_ro
   MARIADB_PASSWORD=...
   ```
   그 뒤 `run-server.ps1` 로 서버를 다시 띄운다.
4. **MCP 클라이언트**: namsic-mcp(`http://localhost:8060/mcp`)가 등록된 프로젝트면 도구가 바로 보인다.
   `~/.claude.json` 의 CNKB_Android 프로젝트에 남은 `mariadb-stag`(SSE) 항목은 지운다.

## 옛 구성 정리 (common-infra, 이전 작업과 별도로)

- EC2 의 MariaDB MCP 컨테이너(`/home/ssm-user/docker-compose.yml`) 중지·삭제.
- terraform: `common-resource` 의 `aws_lb_target_group.mariadb_mcp`·`aws_lb_target_group_attachment.mariadb_mcp`·
  `aws_lb_listener_rule.mariadb_mcp`·`data.aws_ssm_parameter.mariadb_mcp_authorization`, SG 의 `mariadb-mcp = 9001`
  (`common-resource`·`alb` 양쪽).
- Route 53 `maria-mcp.namsic.be`(이전 진행표 4번에서 새로 만들 예정이었다면 생략)·`maria-stag-mcp.namsic.be`,
  SSM 파라미터 `/common-infra/mariadb-mcp/authorization`.

## 문제 해결

| 증상 | 원인·조치 |
|---|---|
| `MARIADB_USER and MARIADB_PASSWORD are not set` | `.env` 설정 후 서버 재시작 |
| `Failed to start 'aws'` | AWS CLI 미설치 또는 PATH 밖 → `AWS_CLI_PATH` |
| `SSM port forwarding ... exited` | 자격 증명 만료, 인스턴스 id 변경, plugin 미설치. 메시지 끝에 aws stderr 가 붙는다 |
| `Access denied ...` | 계정 호스트가 `10.0.136.68` 이 아님(위 2번) 또는 비밀번호 |
| `Could not reach MariaDB through the SSM tunnel` | 재시도까지 실패. EC2·MariaDB 기동 상태, SG 확인 |

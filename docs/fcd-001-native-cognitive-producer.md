# FCD-001 — Produtor Rust Nativo de Observação Cognitiva (`fcd/native-cognitive-producer`)

Implementação nativa do produtor **FCD-001** (`creact.cognitive-observation.v1`) em `4LFR3Dv1/brinecdx`, qualificada contra o receptor real [`ops/creact/foad/cognitive.py`](https://github.com/4LFR3Dv1/brine-factory/blob/fcd/cognitive-session-registry/ops/creact/foad/cognitive.py) do FOAD.

## 1. Genealogia e Base de Engenharia

- **Base branch:** `bcdx/r35-route-sync-hardening` (`3f8c8085dd08eeb7b2670bda4ca0f19545944bf1`, PR #16), que consolida R1 (Runtime Substrate), R2 (WorkspaceState), R3 (WorkGraph durável) e R3.5 (multi-provider cognition routing + route synchronization hardening).
- **Receptor de referência:** `ops/creact/foad/cognitive.py` (PR `4LFR3Dv1/brine-factory#190` / `fcd/cognitive-session-registry@b39a24af`, reconciliado em `integration/neon-factory-reconciliation`).
- **Vínculo de épicos:** `4LFR3Dv1/brinecdx#9` (BCDX-RUNTIME) e `4LFR3Dv1/brine-factory#188` (FCD-001).

## 2. Reconciliação de Contratos (WorkGraph / RuntimeAuthority × App-Server × FOAD)

A investigação da árvore atual de `brinecdx` confirmou uma separação estrita de fronteiras que foi preservada integralmente:

| Camada | Crate / Módulo | Autoridade real | O que **NÃO** possui |
|---|---|---|---|
| **WorkGraph & Runtime Authority** | `codex-brine-runtime` (`authority.rs`, `model.rs`) + `codex-brine-runtime-extension` (`ext/brine-runtime/src/lib.rs`) | Identidade durável de `WorkspaceRecord`, `WorkRecord` (`WorkStatus`, `parent_work`, `assigned_thread: Option<SessionId>`), `WorkGraphSnapshot`, `WorkspaceMaterialState`, `SessionAttachment`. `SessionId` é derivado do `ThreadId` concreto (não da `session_store` compartilhada por subagentes). | Não armazena rota efêmera de modelo/provedor por turno, flags de aprovação ao vivo nem telemetria de socket local. |
| **App-Server & In-Process TUI Runtime** | `codex-app-server` (`outgoing_message.rs`, `cognitive_observation.rs`, `lib.rs`, `in_process.rs`) | Eventos nativos tipados do ciclo de vida de sessões, threads, rotas, turnos e consumo para **ambos** os modos (`codex app-server` standalone e `codex` TUI via `InProcessAppServerClient`). | Sem scraping de terminal, sem OCR, sem inferência heurística de métricas. |
| **Produtor FCD-001** | `codex-brine-runtime::cognitive` (`cognitive.rs`) | Máquina de estados determinística (`CognitiveObservationState`), transporte `AF_UNIX` `SOCK_DGRAM` não bloqueante (`CognitiveObservationProducer`), validação fail-closed, heartbeat de presença (`HeartbeatGuard`) e desconexão graciosa. | Nenhuma autoridade sobre WorkGraph, aprovações, roteamento de modelos ou ciclo de vida da Factory. |

### Mapeamento exato de eventos nativos (zero scraping / zero inferência)

| Evento nativo (`codex-app-server`) | Origem no runtime | Fato FCD-001 emitido |
|---|---|---|
| `ClientResponsePayload::{ThreadStart, ThreadResume, ThreadFork}` | `OutgoingMessageSender::send_response_as_{inner,checked}` | `route` (`model`, `provider`, `effort`) + `status` |
| `ServerNotification::ThreadStarted` | `thread_processor.rs`, `turn_processor.rs` | `status` (+ `route` quando `model`/`model_provider`/`reasoning_effort` presentes) |
| `ServerNotification::ThreadSettingsUpdated` | `bespoke_event_handling.rs:1243` (R3.5 route sync) | `route` (`model`, `provider`, `effort`) |
| `ServerNotification::ThreadStatusChanged` | `thread_status.rs:250` | `status` (`idle`, `active` + `activeFlags`, `notLoaded`, `systemError`) |
| `ServerNotification::{TurnStarted, TurnCompleted}` | `bespoke_event_handling.rs:182,1345` | `turn` (`id`, `status`: `inProgress` \| `completed` \| `interrupted` \| `failed`) |
| `ServerNotification::ThreadTokenUsageUpdated` (thread-scoped ao vivo) | `bespoke_event_handling.rs:1586` | `usage` (`turnId`, `total`, `last`, `cacheWriteInputTokens`, `modelContextWindow`) |
| `ServerNotification::{ThreadClosed, ThreadArchived, ThreadDeleted}` | `thread_lifecycle.rs:455`, `thread_processor.rs:635`, `thread_delete.rs:68` | Remoção explícita da thread do snapshot ativo |
| Encerramento do servidor (`lib.rs`, `in_process.rs`, `Drop`) | `OutgoingMessageSender::shutdown_cognitive_observer()` | Snapshot final com `stream: "disconnected"` (limpa fatos voláteis `status`/`turn`; fatos remanescentes de `route`/`usage` são projetados por `cognitive.py` como `UNKNOWN` / `semantic_unconfirmed`, enquanto `ThreadClosed`/`Archived`/`Deleted` remove a thread) |

**Exclusão explícita de replay histórico:** `request_processors/token_usage_replay.rs` envia `ThreadTokenUsageUpdated` via `send_server_notification_to_connections` apenas para reidratar histórico em uma conexão recém-conectada. Esse caminho **não** dispara o observador cognitivo, impedindo que contadores antigos de rollout sejam carimbados como fatos ao vivo.

## 3. Garantias de Protocolo e Segurança (`creact.cognitive-observation.v1`)

- **Opt-in estrito:** ativado somente quando `CREACT_COGNITIVE_SOCKET` aponta para um caminho absoluto. Quando ausente, nenhum socket nem thread de heartbeat é criado.
- **Transporte `AF_UNIX` `SOCK_DGRAM` não bloqueante:** nunca bloqueia o loop do `app-server` ou TUI (`O_NONBLOCK`, falhas transitórias `ENOENT`/`ECONNREFUSED`/`EAGAIN`/`ENOBUFS` degradam silenciosamente).
- **Verificação de destino antes do envio (`lstat`):** rejeita symlinks, caminhos que não sejam socket Unix (`S_IFSOCK`) e sockets pertencentes a outro UID (`st_uid != geteuid()`).
- **Identidade de processo via kernel:** o receptor Python lê `SO_PASSCRED` / `SCM_CREDENTIALS` (`pid`, `uid`) e `start_ticks` em `/proc/<pid>/stat` diretamente do datagrama entregue pelo kernel; o produtor nunca forja identidade de processo no payload.
- **Sequência e relógios monotônicos:** `sequence >= 1` estritamente crescente; `observed_at` não decrescente; heartbeats preservam os `observed_at` originais de cada fato para que a expiração de fatos (`FACT_TTL = 180s`) continue honesta enquanto a presença do processo (`PRESENCE_TTL = 20s`) é mantida.
- **Reconexão sem estado bloqueante:** como `SOCK_DGRAM` usa `send_to(path)` após validação `lstat`, o produtor sobrevive automaticamente a reinício, `unlink` e rebind do receptor Python (sem perda de monotonicidade de `sequence`).
- **Limite rígido de payload (`<= 8192` bytes, `<= 4` threads):** prioriza threads ativas (`status == active` ou `turn == inProgress`) e descarta/enxuga deterministicamente sem jamais emitir pacote inválido.
- **Fail-closed em IDs e contadores:** `thread_id` ou `turn_id` não-UUID lowercase (como fixtures sintéticas `"turn-1"`) e contadores negativos são omitidos/rejeitados sem fabricar UUIDs.

## 4. Matriz de Testes e Limites de Qualificação

| Suíte | Comando executado na VM (Ubuntu 24.04 · Rust `1.100.0` · Python `3.12`) | Resultado | Classificação |
|---|---|---|---|
| `codex-brine-runtime` (`cognitive_fcd` + `persistence` + `remote`) | `FCD_COGNITIVE_PY_DIR=.../brine-factory/ops/creact RUSTUP_TOOLCHAIN=stable cargo test -p codex-brine-runtime -- --nocapture` | **15 passed, 0 failed** (`7` FCD-001 incluindo `real_python_fcd_cognitive_receiver_end_to_end`, `6` persistence/WorkGraph, `2` remote) | **Qualificado em ambiente isolado** |
| `codex-app-server` (`cognitive_observation`) | `FCD_COGNITIVE_PY_DIR=.../brine-factory/ops/creact RUSTUP_TOOLCHAIN=stable cargo test -p codex-app-server --lib cognitive_observation -- --nocapture` | **2 passed, 0 failed** (incluindo `app_server_outgoing_sender_integrates_with_real_python_fcd_receiver` com `rejected == 0` e exclusão de `token_usage_replay`) | **Qualificado em ambiente isolado** |
| `codex-app-server` (`outgoing_message`) | `RUSTUP_TOOLCHAIN=stable cargo test -p codex-app-server --lib outgoing_message` | **31 passed, 0 failed** | **Qualificado em ambiente isolado** |
| `codex-app-server` (fixture R3.5 reconciliado em `thread_processor_tests.rs`) | `RUSTUP_TOOLCHAIN=stable cargo test -p codex-app-server --lib derive_config_from_params_uses_session_thread_config_model_provider` | **1 passed, 0 failed** (`model_catalog_json: None`, `model_catalog: None`) | **Qualificado em ambiente isolado** |
| `codex-brine-runtime-extension` (WorkGraph / `RuntimeAuthority` / R3.5) | `RUSTUP_TOOLCHAIN=stable cargo test -p codex-brine-runtime-extension` | **12 passed, 0 failed** | **Qualificado em ambiente isolado** |
| Binário real `codex` / `codex app-server` no Ubuntu com `creact-factory-widget-collector.service --cognitive` | Fora da autoridade desta VM | — | **Dependente de homologação física** |

**Total verificado em bancada isolada:** **61 passed, 0 failed** (`0` pacotes rejeitados pelo receptor real `ops/creact/foad/cognitive.py`).

### Critérios restantes de homologação física no Ubuntu
- Execução do binário real `codex` / `codex app-server` com `CREACT_COGNITIVE_SOCKET=/run/user/<uid>/brine-factory/cognitive.sock` conectado ao coletor residente `creact-factory-widget-collector.service --cognitive` na sessão Xfce.
- Conferência de permissões AppArmor/systemd (quando aplicável ao perfil físico) e observação prolongada (> 180s) de `PRESENCE_TTL`/`FACT_TTL` em workload real.

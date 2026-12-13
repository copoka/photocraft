# PhotoCraft — трассировка критериев приёмки TASK.md

- Дата: 2026-12-13
- Truth: `collab/integration` (role-ticket; код в разделе 3)
- Предмет: `TASK.md:101-112` — восемь критериев приёмки; каждый сверен с
  кодом и тестами truth, а не с записью ветки.
- Обозначения: ✅ — критерий закрыт кодом и тестом; ◐ — закрыт частично,
  дыра названа и вынесена в следующий инкремент. Короткие имена тестов в
  таблице: адаптер — `crates/collab-adapter/tests/it/`, сервер —
  `crates/collab-server/tests/it/`, io — `crates/io/tests/it/`.

## Сводка

| # | Критерий TASK | Итог | Доказательство |
|---|---|---|---|
| 1 | Два браузера правят один файл; кисти в разных слоях и в одном тайле сходятся, потерь нет | ✅ | `main.rs:106`, `browser.rs:99`, `host.rs:187`, `transport.rs:84`, server `main.rs:100` |
| 2 | Presence: курсоры, выделение, активный слой, вьюпорт | ✅ | `seam.rs:60` (`PresenceRect`), `112` (`selection`+`viewport`), `panel.rs:15`, `browser.rs` (`two_browser_peers_publish_selection_viewport_and_cursor`), web `collab.rs` (`observe_view`/`paint_presence`), `web.rs:365` |
| 3 | Viewer не пишет; проверка сервером | ✅ | роль в подписанном тикете `peer.role.expiry.mac`; дверь выдаёт её релею до первого кадра (`server.rs` `grant`), `submit`/`undo`/`commit` отказывают по ней: `live.rs` `a_granted_role_outlives_the_join_claim`, server `the_ticket_decides_the_role_and_a_viewer_cannot_write`, `an_editor_ticket_writes_and_does_not_commit` |
| 4 | Undo одного не откатывает правки другого; работает после reconnect | ✅ | `main.rs:139,170`, `live.rs:118,155,296`, `browser.rs:243`, web `collab.rs:1043,1056` |
| 5 | Reconnect после обрыва WS: правки не теряются | ✅ | `live.rs:95,427`, `host.rs:136`, `browser.rs:164,194` |
| 6 | Commit — новая версия в кабинете, исходная доступна; PSD round-trip не хуже одиночного | ✅ | `collab_cabinet.rs:67,96,121,156`, `collab_host.rs:86,102`, `collab_commit.rs:30,85`, `big_psd.rs:106` |
| 7 | Документ 100+ МП не роняет вкладку и сервер; лимиты | ✅ | `big_doc.rs:176` (400 МП), `big_psd.rs:106` (100 МП), `frame.rs`, server `main.rs:166,189,202` |
| 8 | Кириллица и IME; Safari/Firefox; мобильный layout | ✅ | `apps/photocraft-web/e2e` Playwright 3×3 (`Chromium/Firefox/WebKit`); `structure.rs` `StructuralDelta::Text`; `browser_session.rs` codec on deliveries; `collab_host.rs` `Привет, мир` |

## 1. Два браузера, один файл, один тайл

- Дельта тайла — разреженный `TileDelta::Patch`; два актора в одном тайле
  сохраняют пиксели друг друга: `crates/collab-adapter/tests/it/main.rs:106`
  (`two_actors_in_one_tile_keep_each_others_pixels`), применение — только
  изменённые индексы (`main.rs:86`).
- Браузерный автомат: `browser.rs:99` (`two_browser_peers_converge_in_a_frame_loop`),
  `354` (штрих через браузерный конверт), `host.rs:187`
  (`two_browser_profiles_converge_over_a_real_socket`), `transport.rs:84`
  (`two_browsers_converge_through_the_wire`).
- Серверная дверь: `crates/collab-server/tests/it/main.rs:100`
  (`two_clients_converge_through_the_ticket_door`).
- Слои и свойства: `main.rs:518,700,731` — создание/перемещение слоя и
  per-field конфликты без потери чужих правок.

## 2. Presence — закрыт

- Контракт `Presence` несёт четыре поля: `layer: Option<LayerId>`,
  `cursor: Option<(f32, f32)>`, `selection: Option<PresenceRect>` и
  `viewport: Option<PresenceRect>` (`crates/collab-adapter/src/seam.rs:112-118`).
  `PresenceRect` — bounding box в пикселях документа: ADR-0006 ограничивает
  presence 2 KiB, поэтому выделение едет прямоугольником, а не маской.
  Новые поля `#[serde(default)]`: старый кадр `{layer,cursor}` читается.
- Панель показывает все поля (`panel.rs:15-49`), а `is_idle` учитывает их все.
- Браузер: `Lane::observe_view` получает из активного canvas выделение
  (`Surface::known_solid_selection`/`content_bounds`), видимый прямоугольник
  (`CanvasView::visible`) и курсор (`pointer.hover_pos` → `to_doc`); публикация
  коалесцируется и идёт не чаще 10 Гц (ADR-0006), смена слоя — сразу;
  `Lane::paint_presence` рисует чужие viewport/выделение/курсор и метку на
  Foreground-слое (`apps/photocraft-web/src/collab.rs`). После reconnect
  позиция публикуется заново.
- Механика прежняя: latest-wins и веерная рассылка без журнала — `live.rs:334`
  (`presence_is_ephemeral_latest_wins_and_fanned_out`); панель не копит
  историю — `transport.rs:154`; reconnect отдаёт presence заново — `live.rs:469`.
- Тест на два браузера: `browser.rs`
  (`two_browser_peers_publish_selection_viewport_and_cursor`) — два
  browser-автомата публикуют selection/viewport/cursor, поля доходят через
  браузерный конверт, новая запись заменяет их вместе, версия не растёт.
  Геометрия оверлея — `web` `collab::tests::a_presence_rectangle_maps_through_the_canvas_view`.

## 3. Viewer — роль подписана кабинетом и проверяется сервером

- Роль в тикете: `crates/io/src/collab_cabinet.rs` — `peer.role.expiry.mac`,
  keyed BLAKE3 по `room`, `peer`, `role`, `expiry` (домен
  `photocraft-identity-2`); `SignedIdentity { peer, role, expires }`. Подмена
  `viewer` на `owner` в строке тикета — `Forgery`
  (`collab_cabinet.rs` `only_a_signed_ticket_names_a_participant`).
- Дверь: `crates/collab-server/src/server.rs` берёт роль из `SignedIdentity` и
  до первого кадра отдаёт её релею (`MockRelay::grant`), поэтому join с
  `role: Owner` от viewer'а записывает в комнату `Viewer`; `TlsFront` передаёт
  проверенный head дальше без правки, роль переживает хоп.
- Каналы записи: tile delta и undo — `submit` (`relay.rs` `may_edit`),
  commit — `may_commit` (owner); отказы `ReadOnly`/`NotOwner`. Клиентская
  половина (`session.rs`, `browser_session.rs`) принимает роль из ответа
  `Joined`, а не из своего запроса; веб-страница использует `role=` только как
  заявку и гейтит коммит по выданной роли (`collab.rs` `commit_here`).
- Тесты: `live.rs` `a_granted_role_outlives_the_join_claim` (grant сильнее
  заявки, реплика принимает ответ), server
  `the_ticket_decides_the_role_and_a_viewer_cannot_write` (viewer-тикет с
  заявкой owner: join, submit, undo, commit — отказ, версия 0),
  `an_editor_ticket_writes_and_does_not_commit`.

## 4. Per-user undo после reconnect

- Журнал инверсий per-actor: `main.rs:139` (`undo_restores_only_the_actors_tiles`),
  `main.rs:170` (`undo_refuses_a_pixel_another_actor_changed`); свойство —
  `main.rs:411,429`.
- После reconnect: `live.rs:118` (`undo_after_a_reconnect_touches_only_the_actors_pixels`),
  `live.rs:155` (redo), `live.rs:296` (undo переживает компакцию журнала и
  resync). Отказ возвращает шаг — `browser.rs:243`.
- Клавиатура в joined-комнате: Ctrl/Cmd+Z идёт в per-user журнал, а не в
  глобальную историю движка — `apps/photocraft-web/src/collab.rs:1043`;
  два реальных реплики — `collab.rs:1056`
  (`undo_from_one_author_leaves_the_other_authors_change_in_place`).

## 5. Reconnect без потерь

- Хвост журнала по `lastVersion`: `live.rs:95`
  (`a_reconnect_replays_what_the_peer_missed`), разрыв на `Link` —
  `live.rs:427` (`two_clients_over_a_link_survive_a_cut_and_resend`).
- Настоящий сокет: `host.rs:136` (`a_reconnect_replays_the_tail_over_a_socket`).
- Браузерный автомат различает обрыв до и после передачи кадра:
  `browser.rs:164` (resend) и `browser.rs:194` (rejoin, без повторной отправки);
  сокет-очередь — `transport.rs:177`.
- Молчащий пир не режется head-timeout'ом после upgrade — server
  `main.rs:202`.

## 6. Commit: новая версия, исходная, PSD round-trip

- Коммит сериализует документ релея, а не реплику: `live.rs:265`,
  `transport.rs:194`, `collab_commit.rs:30` (`.pcraft`),
  `collab_commit.rs:85` (снапшот + компакция).
- Стор кабинета: `collab_cabinet.rs:67` — коммит переживает рестарт и
  открывается как `.pcraft` комнаты; версия — из `CommitReceipt`, манифест
  `commit.json` с BLAKE3; недописанный/повреждённый стор отвергается, а не
  отдаётся (`collab_cabinet.rs:96`); подписанный тикет и TLS-дверь —
  `collab_cabinet.rs:121,156`.
- Исходная доступна: коммит пишется в отдельный каталог стора; исходный файл
  только читается (`import`), код его не перезаписывает.
- История версий (инкремент 23): каждая версия — свой неизменяемый файл
  `commit-<version>-<digest>.bin`, манифест `commit.json` перечисляет их.
  `latest` — новейшая по умолчанию, `versions()` — список, `read(version)` —
  любая версия после рестарта; размер и BLAKE3 сверяются до выдачи.
  `collab_cabinet.rs` `every_commit_is_kept_and_any_version_reads_back_after_a_restart`,
  `a_damaged_version_is_refused_while_the_newest_still_serves`,
  `a_single_commit_store_opens_as_one_version`; стор прежнего формата читается
  как одна версия.
- PSD: `collab_host.rs:102` — коммит открывается с слоями и текстом комнаты;
  `big_psd.rs:106` — 10 000², три слоя, два автора, commit, переоткрытие;
  слои, пиксели и render-digest совпадают, `PsdFile::from_bytes/to_bytes`
  побайтно стабилен. Паритет одиночного режима — `docs/file-format-parity.md:26`
  (round trip 308/309).

## 7. 100+ МП и лимиты

- 400 МП (4×10 000²): `big_doc.rs:176`; перепрогон 2026-12-13 — join 0.70 мс,
  apply 28.05 мс, undo 2.34 мс, replay 0.09 мс, snapshot 37.50 мс, кадр
  123 Б, снапшот 92 538 Б, peak RSS 19.2 МиБ (порядок совпадает с §5.38/5.40).
- 100 МП PSD: `big_psd.rs:106`; перепрогон 2026-12-13 — source 6 402 340 Б,
  export 1 662 мс, import 13.09 мс, commit 3 380 мс, PSD 10 901 282 Б,
  reopen 1 649 мс, render digest 4 769 мс (5 тайлов), peak RSS 992 МиБ.
- Кадры: `frame.rs:99` (512 КиБ encoded), `146` (8 МиБ decoded до
  распаковки), `109` (нарезка по тайлам), `121,134,160,178,184,191,197`
  (отказы). Сервер: лимит соединений `503` — `main.rs:166`, кадр сверх
  лимита до аллокации — `main.rs:189`, head-timeout — `main.rs:202`;
  health/metrics без тикета — `main.rs:127`.

## 8. Кириллица/IME, Safari/Firefox, мобильный layout — закрыт браузерной приёмкой

- Стенд `apps/photocraft-web/e2e` (Playwright, `@playwright/test`) поднимает
  `collab_e2e_room` — реальный `RelayHost` с production-`FormatCodec` — и
  `harness.html`, который кадрирует настоящую wasm-страницу как кабинет
  (`?host=parent&…`), открывает `room.pcraft` через `craft::web_host` и читает
  `photocraft:session-state`/`presence`. Каждый реплика проверяется коммитом
  собственного документа (`commit_here`, кодек `FormatCodec`) и разбором байтов
  нативным релеем.
- Три теста × три движка — **Chromium 3/3, Firefox 3/3, WebKit 3/3**:
  кириллическая подпись `Привет-…` набирается через Type-инструмент
  (composition-события вокруг символов, которые winit-web доставляет из
  `keydown`), доходит до релея и второго клиента, читается заново после
  reconnect; viewer получает роль `viewer` и отказ commit; viewport 390×844 с
  touch оставляет канвас во весь экран и комнату живой.
- Кириллический текстовый слой: `collab_host.rs` использует `Привет, мир`
  и проверяет его через `.pcraft` и PSD commit. Headless-кейсы:
  `a_text_edit_is_a_structural_delta`, `a_text_delta_refuses_a_competing_edit`,
  `a_cyrillic_text_step_travels_through_real_pcraft_bytes`,
  `a_cyrillic_text_edit_converges_between_clients_over_the_wire`,
  `a_browser_replica_decodes_a_structural_delivery_with_its_codec`.
- Приёмка нашла и закрыла четыре настоящих дефекта: (1) правка
  `LayerContent::Text` не меняла вид layer'а, поэтому `structure::diff` не
  выпускал дельту — добавлен `StructuralDelta::Text`; (2) `BrowserSession`
  декодировал deliveries через `NoCodec` — structural-доставка отказывалась;
  (3) web-lane `submit` возвращался при непустой очереди и не отправлял ни одну
  правку; (4) `std::time::Instant` паникует на wasm32 — заменён на `web_time`;
  `show()` откладывается, пока открыт Type-редактор, чтобы не затирать буфер.
- Окружение `agents`: headless Firefox не даёт WebGL2 (`AllowWebgl2:false`) —
  прогнан windowed под `xvfb-run` с software GL; WebKit требует системные
  библиотеки, sudo на хосте нет — они положены в user-prefix (README стенда).
  Это ограничения хоста, не приложения.

## Гейты

Запущено на `agents` с этой головы truth (2026-12-13; `set -e`, поэтому
падение ранней команды остановило бы прогон):

- `cargo test -p photocraft-collab-adapter -p photocraft-collab-server` —
  адаптер **119/119** (16 unit + 103 it), сервер **8/8** (2 unit + 6 it),
  0 failed;
- `cargo test -p photocraft-io --test it collab` — **11/11**;
- `CRAFT_BIG_DOC=1 cargo test -p photocraft-collab-adapter --test it big_doc`
  — **1/1** (14 штрихов, 400 МП);
- `CRAFT_BIG_PSD=1 cargo test -p photocraft-io --test it big_psd` — **1/1**
  (100 МП PSD, commit + reopen).
- clippy/layers/fmt на этой голове — §5.45 (код с тех пор не менялся;
  добавлен только этот документ).

## Гейт presence-v2 (2026-12-13)

Запущено на `agents` с головы `collab/presence-v2` (код presence-v2,
`set -e`; результаты — вывод команд, не запись ветки):

- `cargo test -p photocraft-collab-adapter -p photocraft-collab-server
  -p photocraft-web` — адаптер **16 unit + 104 it = 120/120**, сервер
  **2 unit + 6 it = 8/8**, web **45/45**, 0 failed; новый
  `two_browser_peers_publish_selection_viewport_and_cursor` и
  `a_presence_rectangle_maps_through_the_canvas_view` — ok;
- `cargo check -p photocraft-web --target wasm32-unknown-unknown
  --features collab` — ok (pre-existing warnings `preset_bridge` unused
  imports и `ui-egui` dead code — не из presence);
- `cargo clippy -p photocraft-collab-server -p photocraft-collab-adapter
  --all-targets -- -D warnings` — чисто;
- `cargo clippy -p photocraft-web --target wasm32-unknown-unknown
  --features collab` — без новых замечаний по `collab.rs`/`web.rs`;
- `cargo fmt --all --check` — чисто.

## Следующие инкременты из трассировки

1. `photocraft-browser-acceptance` — **закрыт** (2026-12-13): стенд
   `apps/photocraft-web/e2e`, 3×3 зелёные, четыре дефекта исправлены (см. §8).
2. Общий контракт `craft-crdt`/`craft-libs#160` в пин — заменить локальный
   `DocumentCodec`/`seam` общим; production-кодек — источник.
3. `photocraft-commit-history` — **закрыт** (2026-12-13): стор кабинета
   хранит все версии, `latest` — по умолчанию, `read(version)` — любая
   (см. §6).

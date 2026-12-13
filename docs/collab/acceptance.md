# PhotoCraft — трассировка критериев приёмки TASK.md

- Дата: 2026-12-13
- Truth: `collab/integration` `1088bee562` (+ этот документ)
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
| 2 | Presence: курсоры, выделение, активный слой, вьюпорт | ◐ | `seam.rs:58` (`layer`+`cursor`), `panel.rs:17`, `live.rs:334,469`; выделения и вьюпорта нет, приложение публикует только слой |
| 3 | Viewer не пишет; проверка сервером | ◐ | `relay.rs:204`, `session.rs:312`, `live.rs:75`, `browser.rs:285`; роль приходит из `Join`/query, а не из тикета кабинета |
| 4 | Undo одного не откатывает правки другого; работает после reconnect | ✅ | `main.rs:139,170`, `live.rs:118,155,296`, `browser.rs:243`, web `collab.rs:1043,1056` |
| 5 | Reconnect после обрыва WS: правки не теряются | ✅ | `live.rs:95,427`, `host.rs:136`, `browser.rs:164,194` |
| 6 | Commit — новая версия в кабинете, исходная доступна; PSD round-trip не хуже одиночного | ✅ | `collab_cabinet.rs:67,96,121,156`, `collab_host.rs:86,102`, `collab_commit.rs:30,85`, `big_psd.rs:106` |
| 7 | Документ 100+ МП не роняет вкладку и сервер; лимиты | ✅ | `big_doc.rs:176` (400 МП), `big_psd.rs:106` (100 МП), `frame.rs`, server `main.rs:166,189,202` |
| 8 | Кириллица и IME; Safari/Firefox; мобильный layout | ◐ | IME-логика `ui-egui/.../ime_tests.rs:49,76,97,111`; кириллицы, браузерного e2e и мобильной раскладки нет |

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

## 2. Presence — частично

- Контракт `Presence` несёт два поля: `layer: Option<LayerId>` и
  `cursor: Option<(f32, f32)>` (`crates/collab-adapter/src/seam.rs:58-66`);
  панель показывает ровно их (`src/panel.rs:17-31`). Выделения и вьюпорта в
  типе нет — это записано в комментарии seam как «v1 … the shared presence
  contract will widen this to a selection and a viewport».
- Механика: latest-wins и веерная рассылка без журнала — `live.rs:334`
  (`presence_is_ephemeral_latest_wins_and_fanned_out`); панель не копит
  историю — `transport.rs:154`; reconnect отдаёт presence заново — `live.rs:469`.
- Дыра: `apps/photocraft-web/src/collab.rs:753-755` публикует только активный
  слой (`cursor: None`); курсор мыши в комнату не уходит. Выделение и вьюпорт
  не разносятся ни адаптером, ни приложением.
- Следующий инкремент `photocraft-presence-v2`: расширить `Presence`
  (`selection`, `viewport`), публиковать курсор из canvas-события и рисовать
  чужие курсоры/выделение в оверлее; тест — два браузерных автомата и
  latest-wins по каждому полю.

## 3. Viewer — проверка сервером есть, происхождение роли — дыра

- Локальный отказ: `session.rs:312,335,344` (`ReadOnly` до отправки);
  `browser.rs:285` (`a_viewer_cannot_submit_or_undo`).
- Серверный отказ: авторитетный релей проверяет роль на `submit` и `undo` —
  `relay.rs:204` (`a_viewer_is_refused_before_the_edit_leaves_the_process_and_by_the_relay`,
  `live.rs:75`), коммит — только owner (`relay.rs:161`, `codec.rs:296`).
  Кабинетный листенер — тот же `RelayService` (`crates/collab-server/src/server.rs`),
  отдельной проверки роли в двери нет.
- Дыра: роль объявляет клиент в `Join` (`wire.rs:236`, `relay.rs:171-181`);
  веб-приложение берёт её из query `role` (`apps/photocraft-web/src/collab.rs:66-111`).
  Тикет кабинета подписывает только `room/peer/expiry`
  (`crates/io/src/collab_cabinet.rs:223,268`) — подмена `?role=owner` даёт
  право писать и коммитить. Серверная проверка защищает от viewer'а, который
  сам себе не поднял роль, но не от изменённого URL.
- Следующий инкремент `photocraft-role-ticket`: положить роль в подписанный
  тикет (или отдавать её кабинету по peer'у) и брать роль на двери из
  `SignedIdentity`, а не из `Join`/query; тест — тикет viewer'а с `role=owner`
  в query получает `ReadOnly`/`403`.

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
  только читается (`import`), код его не перезаписывает. Ограничение: стор
  хранит **последний** коммит (`store` заменяет `commit.bin`/`commit.json`),
  истории версий нет — если кабинету нужны все версии, это отдельный
  инкремент.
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

## 8. Кириллица/IME, Safari/Firefox, мобильный layout — частично

- IME-логика текстового инструмента покрыта тестами `egui::ImeEvent`:
  `crates/ui-egui/src/tools/type_tool/ime_tests.rs:49` (поздний commit после
  внешней правки), `76` (смена слоя), `97` (удаление вокруг — один undo),
  `111` (новый документ); преedit с не-ASCII символом — `ime_tests.rs:68`
  (`"に"`), то есть IME-путь проверен на нелатинице.
- Дыры: (а) кириллица в текстовом слое комнаты не проверяется ни одним
  тестом — `collab_host.rs` использует латинский `Shared canvas`; (б) нет
  браузерного e2e: в дереве нет Playwright/`*.spec.ts`, Safari и Firefox
  проверяются только по коду (`diagnostics.rs` узнаёт формулировку Safari для
  trap'а, но это не приёмка); (в) `apps/photocraft-web/index.html:5` содержит
  только `viewport`, адаптивной раскладки панелей и touch-сценария нет.
- Следующий инкремент `photocraft-browser-acceptance`: Playwright-стенд
  (Chromium/Firefox/WebKit) поднимает комнату, вводит кириллицу через
  composition-события, проверяет presence/undo/commit и мобильный viewport;
  кириллический текстовый слой — отдельный headless-кейс `collab_host`
  (текст «Привет, мир» переживает `.pcraft`/PSD и commit).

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

## Следующие инкременты из трассировки

1. `photocraft-presence-v2` — selection + viewport в `Presence`, публикация
   курсора из браузера, оверлей чужих курсоров/выделения.
2. `photocraft-role-ticket` — роль в подписанном тикете кабинета; дверь
   берёт её из `SignedIdentity`, `?role=` больше не авторитет.
3. `photocraft-browser-acceptance` — Playwright по Chromium/Firefox/WebKit,
   кириллица через composition, мобильный viewport; кириллический текстовый
   слой в `collab_host`.
4. (Опционально) `photocraft-commit-history` — хранить несколько версий
   коммита, если кабинету нужна история, а не последняя версия.

#!/bin/bash
# Native E2E of the rendered Settings window through macOS Accessibility.
# It runs a built QADREN.app and a local Worker on a disposable data root
# (QADREN_DATA_ROOT). The user's Registry, JobStore, and files stay untouched.
# Requirements: a logged-in macOS session and Accessibility permission for the
# process that runs this script. The script takes keyboard focus briefly.
set -euo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

for cmd in xcrun sqlite3 defaults; do
  command -v "$cmd" >/dev/null || { echo "Missing test tool: $cmd" >&2; exit 1; }
done

export MACOSX_DEPLOYMENT_TARGET=13.0
ARCH="$(uname -m)"
case "$ARCH" in
  arm64) TARGET="aarch64-apple-darwin" ;;
  x86_64) TARGET="x86_64-apple-darwin" ;;
  *) echo "Unsupported macOS arch: $ARCH" >&2; exit 1 ;;
esac
[[ "${SKIP_BUILD:-0}" == "1" ]] || bash scripts/build-macos.sh >/dev/null

# The Unix socket path must stay short, so use /tmp.
TEST_ROOT="$(cd "$(mktemp -d /tmp/qe.XXXXXX)" && pwd -P)"
FAILURE_LOG="${QADREN_E2E_FAILURE_LOG:-/tmp/qadren-settings-e2e-last-failure.log}"
# Run a private copy of the bundle. Another check can rebuild dist/ meanwhile.
APP="$TEST_ROOT/QADREN.app"
APP_SOURCE="${E2E_APP_SOURCE:-$ROOT/dist/QADREN.app}"
[[ -d "$APP_SOURCE" ]] || { echo "Missing E2E app bundle: $APP_SOURCE" >&2; exit 1; }
ditto "$APP_SOURCE" "$APP"
# The Worker of the bundle uses the real Trash of the user when it replaces a
# file. The test Worker gets the test-only feature and its own Trash.
cargo build --release --features ui-test-fixtures --manifest-path core/Cargo.toml --target "$TARGET" \
  --bin qadren-worker --lib >/dev/null 2>&1
WORKER="$TEST_ROOT/qadren-worker"
cp "$ROOT/core/target/$TARGET/release/qadren-worker" "$WORKER"
mkdir -p "$TEST_ROOT/trash"
export QADREN_TEST_TRASH_DIR="$TEST_ROOT/trash"
BUNDLE_ID="$(plutil -extract CFBundleIdentifier raw "$APP/Contents/Info.plist")"
DATA="$TEST_ROOT/data"
SRC="$TEST_ROOT/src"
DST="$TEST_ROOT/dst"
mkdir -m 700 "$DATA"
mkdir -p "$SRC/sub" "$DST"
DRIVER="$TEST_ROOT/settings-e2e-driver"
xcrun swiftc -O -target "$ARCH-apple-macos13.0" -framework AppKit -framework ApplicationServices \
  platform/macos/Tests/SettingsE2EDriver.swift -o "$DRIVER"

# The Finder open panel starts in NSNavLastRootDirectory. Keep the user's value.
NAV_KEY=NSNavLastRootDirectory
OLD_NAV="$(defaults read "$BUNDLE_ID" "$NAV_KEY" 2>/dev/null || true)"
APP_PID=""
WORKER_PID=""
cleanup() {
  [[ -n "$APP_PID" ]] && kill "$APP_PID" 2>/dev/null || true
  [[ -n "$WORKER_PID" ]] && kill "$WORKER_PID" 2>/dev/null || true
  if [[ -n "$OLD_NAV" ]]; then defaults write "$BUNDLE_ID" "$NAV_KEY" "$OLD_NAV"
  else defaults delete "$BUNDLE_ID" "$NAV_KEY" 2>/dev/null || true; fi
  if [[ "${E2E_KEEP_ROOT:-0}" == "1" ]]; then
    echo "Retained disposable E2E root: $TEST_ROOT"
  else
    rm -rf -- "$TEST_ROOT"
  fi
}
trap cleanup EXIT

step() { echo "== $*"; }
fail() {
  echo "FAIL: $*" >&2
  printf 'FAIL: %s\nroot: %s\n' "$*" "$TEST_ROOT" >"$FAILURE_LOG"
  if [[ -n "$APP_PID" ]]; then
    "$DRIVER" "$APP_PID" dump Настройки >"$TEST_ROOT/failure-dump.txt" 2>/dev/null || true
    sed -n 1,80p "$TEST_ROOT/failure-dump.txt" >&2
    sed -n 1,200p "$TEST_ROOT/failure-dump.txt" >>"$FAILURE_LOG"
  fi
  # Debug aid: keep the app open for inspection.
  [[ -n "${E2E_PAUSE_ON_FAIL:-}" ]] && { echo "paused: pid $APP_PID root $TEST_ROOT" >&2; sleep 600; }
  exit 1
}
ensure_settings_window() {
  "$DRIVER" "$APP_PID" dump Настройки >/dev/null 2>&1 && return 0
  "$DRIVER" "$APP_PID" menu Window Настройки >/dev/null 2>&1 || return 1
  wait_for 30 "$DRIVER" "$APP_PID" dump Настройки >/dev/null 2>&1
}
ax() {
  local attempt output
  for attempt in $(seq 1 150); do
    if output="$("$DRIVER" "$APP_PID" "$@" 2>&1)"; then
      [[ -n "$output" ]] && printf '%s\n' "$output"
      return 0
    fi
    if [[ "$output" == *"window not found:"* ]]; then
      if [[ "${2:-}" == "Настройки" ]]; then
        ensure_settings_window || true
      fi
      sleep 0.2
      continue
    fi
    [[ -n "$output" ]] && printf '%s\n' "$output" >&2
    fail "step failed: $*"
  done
  [[ -n "$output" ]] && printf '%s\n' "$output" >&2
  fail "step failed after waiting for the window: $*"
}
confirm_field() {
  local attempt
  for attempt in $(seq 1 150); do
    "$DRIVER" "$APP_PID" confirm "$@" >/dev/null 2>&1 && return 0
    sleep 0.2
  done
  fail "step failed: confirm $*"
}
jobs_sql() { sqlite3 "$DATA/jobs.sqlite3" "$1"; }
wait_for() {
  local seconds="$1"; shift
  for _ in $(seq 1 $((seconds * 5))); do "$@" && return 0; sleep 0.2; done
  "$@"
}

# Choose a folder through the in-app browser and the Finder open panel.
choose_folder() {
  # The Scenario editor has one inline folder browser per endpoint. Open the
  # path field of panel $index, go to the folder, and make it the root. The
  # browser does not follow symbolic links, so use the physical path.
  local index="$1" folder
  folder="$(cd "$2" && pwd -P)"
  ax press Настройки AXButton "Перейти к папке" "$index"
  ax wait Настройки AXTextField "Путь к папке"
  ax set Настройки AXTextField "Путь к папке" "$folder"
  ax press Настройки AXButton "Открыть путь" 0
  ax gone Настройки AXTextField "Путь к папке"
  ax press Настройки AXButton "Сделать корнем" "$index"
  # A protected folder can show a one-time macOS access prompt; the owner
  # answers it. Wait long enough for that answer.
  ax wait Настройки AXStaticText "$folder" 120
}

# Create a Scenario in the open Scenario list. $4=two_way selects both directions.
create_scenario() {
  local name="$1" left="$2" right="$3" mode="${4:-one_way}"
  ax press Настройки AXButton "Создать сценарий" 0
  ax wait Настройки AXTextField "Название сценария"
  ax set Настройки AXTextField "Название сценария" "$name"
  [[ "$mode" == "two_way" ]] && ax press Настройки AXButton "В обе стороны"
  choose_folder 0 "$left"
  choose_folder 1 "$right"
  ax press Настройки AXButton "Создать сценарий" 0
  if [[ "$mode" != "two_way" ]]; then
    ax wait Настройки AXButton "Подтвердить и сохранить" 5
    ax press Настройки AXButton "Подтвердить и сохранить"
  fi
  ax gone Настройки AXTextField "Название сценария" 10
  ax wait Настройки AXStaticText "$name"
}
open_plan() {
  ax within Настройки "$1" AXButton "Проверить план"
  ax wait Настройки AXStaticText "План сценария"
  ax wait Настройки AXStaticText "$1" 10
}
regtool_build() {
  [[ -x "$TEST_ROOT/settings-e2e-registry" ]] && return 0
  REGTOOL="$TEST_ROOT/settings-e2e-registry"
  # The Registry bridge uses types from the whole app; QADRENApp has its own @main.
  local sources=()
  for f in platform/macos/QADREN/*.swift platform/macos/QADREN/Widgets/*.swift; do
    [[ "$f" == */QADRENApp.swift ]] || sources+=("$f")
  done
  xcrun swiftc -O -target "$ARCH-apple-macos13.0" -framework SwiftUI -framework AppKit -framework Foundation \
    -framework ServiceManagement -framework NetFS -framework Network -framework UserNotifications -framework Security \
    "${sources[@]}" platform/macos/Tests/SettingsE2ERegistryTool.swift \
    "$ROOT/core/target/$TARGET/release/libqadren_core.a" -o "$REGTOOL"
}
regtool() { QADREN_DATA_ROOT="$DATA" "$TEST_ROOT/settings-e2e-registry" "$@"; }
# E2E_SECTIONS="negative" runs only the named sections after the shared setup.
section() { [[ -z "${E2E_SECTIONS:-}" || " $E2E_SECTIONS " == *" $1 "* ]]; }
settings_window_exists() { "$DRIVER" "$APP_PID" dump Настройки >/dev/null 2>&1; }
to_scenario_list() {
  if ! wait_for 5 settings_window_exists; then
    echo "   WARNING: the Settings window was not open; opening it again" >&2
    ax menu Window Настройки
    ax wait Настройки AXStaticText "Сценарии" 30
  fi
  "$DRIVER" "$APP_PID" press Настройки AXButton "Назад" 2>/dev/null || true
  ax select Настройки "Сценарии"
  ax wait Настройки AXButton "Создать сценарий"
}
jobs_count() { jobs_sql "select count(*) from jobs"; }
# The Synchronize button names the exact scope of one run in its
# accessibility value, for example "Создать: 3 · Заменить: 1".
scope_is() { "$DRIVER" "$APP_PID" dump Настройки 2>/dev/null | grep -E "AXButton Синхронизировать \| $1\$" >/dev/null; }
wait_scope() { wait_for "${2:-10}" scope_is "$1" || fail "the Synchronize scope is not '$1'"; }
synchronize() { wait_scope "$@"; ax press Настройки AXButton "Синхронизировать"; }
registry_sql() { sqlite3 "$DATA/connections.sqlite3" "$1"; }
scenario_run_completed() { [[ "$(registry_sql "select count(*) from scenario_runs where state='completed'")" -ge 1 ]]; }
has_files() { [[ -n "$(ls -A "$1")" ]]; }

printf 'alpha\n' > "$SRC/a.txt"
printf 'bravo\n' > "$SRC/b.txt"
printf 'charlie\n' > "$SRC/sub/c.txt"

start_test_app() {
  APP_PID=""
  QADREN_DATA_ROOT="$DATA" "$APP/Contents/MacOS/QADREN" \
    -ApplePersistenceIgnoreState YES -qadren.theme "$1" >"$TEST_ROOT/app.log" 2>&1 &
  APP_PID=$!
  wait_for 10 kill -0 "$APP_PID" || fail "test app did not start"
  wait_for 10 "$DRIVER" "$APP_PID" activate >/dev/null 2>&1 || fail "test app did not activate"
}
capture_archive() {
  ax resize Настройки 760 560
  ax reveal Настройки AXTextField "Размер тома в МиБ"
  ax capture Настройки "$E2E_CAPTURE_DIR/archive-$1-compact.png"
  ax resize Настройки 980 700
  ax reveal Настройки AXTextField "Размер тома в МиБ"
  ax capture Настройки "$E2E_CAPTURE_DIR/archive-$1.png"
}

# Seed before the app opens its Registry and Settings model. Native helper
# compilation must not leave the UI test waiting for user focus for minutes.
if section archive; then
  regtool_build
  mkdir -p "$TEST_ROOT/archive-copy"
  ARCHIVE_ID="$(regtool setup-archive "E2E archive" "$TEST_ROOT/archive-copy")"
fi

step "Start the Worker and the app on the disposable data root"
QADREN_TEST_BATCH_CHILD_DELAY_MS=1000 \
"$WORKER" --socket "$DATA/worker.sock" --registry "$DATA/connections.sqlite3" --jobs "$DATA/jobs.sqlite3" \
  >"$TEST_ROOT/worker.log" 2>&1 &
WORKER_PID=$!
wait_for 10 test -S "$DATA/worker.sock" || fail "Worker socket did not appear"
start_test_app "${E2E_THEME:-dark}"
ax wait monitoring "*" "WORKER UP" 60

step "This Mac exists by default, and no second one can be added"
ax menu Window Настройки
ax wait Настройки AXTextField "Этот Mac"
[[ "$(sqlite3 "$DATA/connections.sqlite3" "select count(*) from storage_connections where adapter='local_filesystem'")" == 1 ]] \
  || fail "This Mac is not exactly one Local Filesystem connection"
ax press Настройки AXButton "Добавить подключение"
ax wait Настройки AXStaticText "Уже подключён" 5
ax press Настройки AXButton "Назад"
ax gone Настройки AXStaticText "Уже подключён" 5

if section archive; then
step "Archive: native size validation and immutable revision round-trip"
to_scenario_list
ax wait Настройки AXStaticText "E2E archive" 15
ax within Настройки "E2E archive" AXButton "Изменить"
ax wait Настройки AXTextField "Размер тома в МиБ"
ax set Настройки AXTextField "Размер тома в МиБ" "0"
ax wait Настройки AXStaticText "Введите целое число"
ax enabled Настройки AXButton "Сохранить изменения" false
ax set Настройки AXTextField "Размер тома в МиБ" "2048"
ax enabled Настройки AXButton "Сохранить изменения" true
ax set Настройки AXComboBox "Хранить предыдущие копии" "-1"
confirm_field Настройки AXComboBox "Хранить предыдущие копии"
ax wait Настройки AXStaticText "Введите неотрицательное целое число"
ax enabled Настройки AXButton "Сохранить изменения" false
ax set Настройки AXComboBox "Хранить предыдущие копии" "2"
confirm_field Настройки AXComboBox "Хранить предыдущие копии"
ax gone Настройки AXStaticText "Введите неотрицательное целое число"
ax enabled Настройки AXButton "Сохранить изменения" true
if [[ -n "${E2E_CAPTURE_DIR:-}" ]]; then
  mkdir -p "$E2E_CAPTURE_DIR"
  capture_archive "${E2E_THEME:-dark}"
fi
ax press Настройки AXButton "Сохранить изменения"
ax wait Настройки AXStaticText "Источник всегда прав"
ax alert Настройки "Подтвердить"
ax gone Настройки AXTextField "Размер тома в МиБ" 10
[[ "$(registry_sql "select volume_bytes from scenario_revision_archives where scenario_id='$ARCHIVE_ID' and revision=2")" == "2147483648" ]] || fail "archive size did not persist"
[[ "$(registry_sql "select keep_previous from scenario_revision_archives where scenario_id='$ARCHIVE_ID' and revision=2")" == "2" ]] || fail "archive retention count did not persist"
ax within Настройки "E2E archive" AXButton "Изменить"
ax wait Настройки AXTextField "Размер тома в МиБ"
ax set Настройки AXComboBox "Хранить предыдущие копии" "Все"
confirm_field Настройки AXComboBox "Хранить предыдущие копии"
ax press Настройки AXButton "Сохранить изменения"
ax wait Настройки AXStaticText "Источник всегда прав"
ax alert Настройки "Подтвердить"
ax gone Настройки AXTextField "Размер тома в МиБ" 10
[[ "$(registry_sql "select count(*) from scenario_revision_archives where scenario_id='$ARCHIVE_ID' and revision=3 and keep_previous is null")" == "1" ]] || fail "unlimited archive retention did not persist"
ax within Настройки "E2E archive" AXButton "Изменить"
ax wait Настройки AXTextField "Размер тома в МиБ"
if [[ -n "${E2E_CAPTURE_DIR:-}" ]]; then
  # Appearance is a launch argument of this disposable instance, not a
  # persistent change to the user's application or macOS preferences.
  kill "$APP_PID"
  test_app_gone() { ! kill -0 "$APP_PID" 2>/dev/null; }
  wait_for 10 test_app_gone || fail "test app did not stop"
  SECOND_THEME=light
  [[ "${E2E_THEME:-dark}" == "light" ]] && SECOND_THEME=dark
  start_test_app "$SECOND_THEME"
  ax wait monitoring "*" "WORKER UP" 60
  ax menu Window Настройки
  to_scenario_list
  ax within Настройки "E2E archive" AXButton "Изменить"
  ax wait Настройки AXTextField "Размер тома в МиБ"
  capture_archive "$SECOND_THEME"
fi
ax wait Настройки AXComboBox "Хранить предыдущие копии"
ax press Настройки AXButton "Отдельные файлы"
ax gone Настройки AXComboBox "Хранить предыдущие копии"
ax wait Настройки AXButton "Простая синхронизация"
ax gone Настройки AXTextField "Размер тома в МиБ"
ax press Настройки AXButton "Сохранить изменения"
ax wait Настройки AXStaticText "Источник всегда прав"
ax alert Настройки "Подтвердить"
ax gone Настройки AXTextField "Название сценария" 10
[[ "$(registry_sql "select count(*) from scenario_revision_archives where scenario_id='$ARCHIVE_ID' and revision=4")" == "0" ]] || fail "archive switch did not persist"
fi

if section one_way; then
step "Create a one-way Scenario in Settings"
to_scenario_list
create_scenario "E2E one-way" "$SRC" "$DST"

step "Preview the plan and run the Create batch"
open_plan "E2E one-way"
synchronize "Создать: 3"
wait_for 20 test -f "$DST/sub/c.txt" || fail "nested file was not created"
cmp -s "$SRC/a.txt" "$DST/a.txt" && cmp -s "$SRC/b.txt" "$DST/b.txt" && cmp -s "$SRC/sub/c.txt" "$DST/sub/c.txt" \
  || fail "destination bytes differ from the source"
ax gone Настройки "*" "Выполнение пакета" 20
ax wait Настройки AXStaticText "без действия" 30
ax gone Настройки AXButton "Создать копию" 10
[[ "$(jobs_sql "select count(*) from jobs where state='completed' and scenario_id is not null")" == 3 ]] \
  || fail "expected 3 completed Scenario Jobs: $(jobs_sql 'select id, state from jobs')"
[[ "$(jobs_sql "select count(*) from jobs where state<>'completed'")" == 0 ]] || fail "a Job is not completed"

step "Update: declining the replacement changes nothing"
printf 'alpha changed by the source\n' > "$SRC/a.txt"
ax press Настройки AXButton "Проверить план" 0
ax wait Настройки AXButton "Заменить файл"
ax press Настройки AXButton "Заменить файл" 0
ax wait Настройки AXStaticText "Заменить существующий файл?"
ax alert Настройки "Отмена"
ax gone Настройки AXStaticText "Заменить существующий файл?"
[[ "$(cat "$DST/a.txt")" == "alpha" ]] || fail "declined replacement changed the destination"
[[ "$(jobs_sql "select count(*) from jobs")" == 3 ]] || fail "declined replacement created a Job"

step "Update: confirmed replacement writes the exact source bytes"
ax press Настройки AXButton "Заменить файл" 0
ax wait Настройки AXStaticText "Заменить существующий файл?"
ax alert Настройки "Заменить файл"
wait_for 20 cmp -s "$SRC/a.txt" "$DST/a.txt" || fail "confirmed replacement did not write the source bytes"
ax gone Настройки AXButton "Заменить файл" 20
[[ "$(jobs_sql "select count(*) from jobs where state='completed'")" == 4 ]] \
  || fail "expected 4 completed Jobs: $(jobs_sql 'select id, state from jobs')"

step "Close and reopen Settings: the Scenario and its state persist"
ax close Настройки
ax menu Window Настройки
ax wait Настройки AXStaticText "Сценарии" 10
ax select Настройки "Сценарии"
ax wait Настройки AXStaticText "E2E one-way"
ax press Настройки AXButton "Проверить план" 0
ax wait Настройки AXStaticText "без действия" 20
ax gone Настройки AXButton "Создать копию" 2
ax gone Настройки AXButton "Заменить файл" 2

step "Monitoring shows the Scenario and its finished run from the same Registry"
# The panel layout is in the user defaults of the app. The Scenarios widget
# is in the default layout; a user layout can omit it.
if "$DRIVER" "$APP_PID" wait monitoring AXStaticText "СЦЕНАРИИ" 5 2>/dev/null; then
  ax wait monitoring "*" "E2E one-way, из Этот Mac в Этот Mac" 15
  # The Worker closes the run on its next pass after the last file.
  ax gone monitoring "*" "E2E one-way, из Этот Mac в Этот Mac, выполняется" 120
else
  echo "   the panel has no Scenarios widget; skipped"
fi
wait_for 30 scenario_run_completed \
  || fail "the Scenario Run did not complete: $(registry_sql 'select state, error from scenario_runs')"

fi

if section two_way; then
step "Two-way: Create runs in both directions"
LEFT="$TEST_ROOT/left"; RIGHT="$TEST_ROOT/right"
mkdir -p "$LEFT" "$RIGHT"
printf 'left one\n' > "$LEFT/l1.txt"
printf 'right one\n' > "$RIGHT/r1.txt"
to_scenario_list
create_scenario "E2E two-way" "$LEFT" "$RIGHT" two_way
open_plan "E2E two-way"
synchronize "Создать: 2"
wait_for 20 test -f "$LEFT/r1.txt" || fail "right-to-left Create did not run"
wait_for 20 test -f "$RIGHT/l1.txt" || fail "left-to-right Create did not run"
ax gone Настройки "*" "Выполнение пакета" 20
cmp -s "$LEFT/l1.txt" "$RIGHT/l1.txt" && cmp -s "$LEFT/r1.txt" "$RIGHT/r1.txt" || fail "two-way bytes differ"

step "Two-way: a content conflict needs an explicit source and consent"
printf 'left edit, longer\n' > "$LEFT/l1.txt"
printf 'right edit\n' > "$RIGHT/l1.txt"
JOBS_BEFORE="$(jobs_sql "select count(*) from jobs")"
ax press Настройки AXButton "Проверить план" 0
ax wait Настройки AXStaticText "конфликт"
ax within Настройки "l1.txt" AXButton "Добавить в очередь конфликтов"
ax wait Настройки AXStaticText "Альтернативная очередь конфликтов"
ax pick Настройки "Выберите источник" 0 "Левая сторона"
ax press Настройки AXButton "Заменить из источника"
ax wait Настройки AXButton "Выполнить замену из источника"
ax press Настройки AXButton "Выполнить замену из источника"
ax wait Настройки AXStaticText "Выполнить решение конфликта?"
ax alert Настройки "Отмена"
[[ "$(cat "$RIGHT/l1.txt")" == "right edit" ]] || fail "declined conflict replacement changed the file"
[[ "$(jobs_sql "select count(*) from jobs")" == "$JOBS_BEFORE" ]] || fail "declined conflict replacement created a Job"
ax press Настройки AXButton "Выполнить замену из источника"
ax wait Настройки AXStaticText "Выполнить решение конфликта?"
ax alert Настройки "Заменить файл"
wait_for 20 cmp -s "$LEFT/l1.txt" "$RIGHT/l1.txt" || fail "confirmed conflict replacement did not copy the left bytes"

step "Two-way: a deletion needs an explicit decision and consent"
rm "$LEFT/r1.txt"
ax press Настройки AXButton "Проверить план" 0
ax wait Настройки AXStaticText "нужно отдельное решение"
ax within Настройки "r1.txt" AXButton "Добавить в очередь конфликтов"
ax wait Настройки AXStaticText "конфликт удаления"
ax pick Настройки "Выберите источник" 0 "Левая сторона"
ax press Настройки AXButton "Удалить как в источнике"
ax wait Настройки AXButton "Подтвердить удаление файла"
ax press Настройки AXButton "Подтвердить удаление файла"
ax wait Настройки AXStaticText "Удалить файл как в источнике?"
ax alert Настройки "Отмена"
[[ -f "$RIGHT/r1.txt" ]] || fail "declined deletion removed the file"
ax press Настройки AXButton "Подтвердить удаление файла"
ax wait Настройки AXStaticText "Удалить файл как в источнике?"
ax alert Настройки "Удалить файл"
wait_for 20 test ! -e "$RIGHT/r1.txt" || fail "confirmed deletion did not remove the selected file"
[[ -f "$RIGHT/l1.txt" ]] || fail "deletion changed another file"
[[ "$(jobs_sql "select count(*) from jobs where state not in ('completed')")" == 0 ]] \
  || fail "a Job is not completed: $(jobs_sql "select id, state from jobs where state<>'completed'")"

fi

if section cancel; then
step "Batch cancellation stops after the current file; reopened Settings shows the result"
BIG="$TEST_ROOT/big"; BIGDST="$TEST_ROOT/bigdst"
mkdir -p "$BIG" "$BIGDST"
for i in $(seq -w 1 80); do dd if=/dev/urandom of="$BIG/f$i.bin" bs=1m count=4 2>/dev/null; done
to_scenario_list
create_scenario "E2E cancel" "$BIG" "$BIGDST"
open_plan "E2E cancel"
synchronize "Создать: 80"
ax wait Настройки AXButton "Остановить после текущего файла" 30
ax press Настройки AXButton "Остановить после текущего файла"
ax wait Настройки AXStaticText "Пакет остановлен по запросу" 120
ax gone Настройки "*" "Выполнение пакета" 10
COPIED="$(ls "$BIGDST" | wc -l | tr -d ' ')"
CANCELLED="$(registry_sql "select count(*) from scenario_create_batch_children where state='cancelled'")"
echo "   copied $COPIED of 80, cancelled $CANCELLED"
(( COPIED < 80 && CANCELLED > 0 )) || fail "cancellation did not stop the batch (copied $COPIED, cancelled $CANCELLED)"
(( COPIED + CANCELLED == 80 )) || fail "batch children are not all completed or cancelled"
[[ "$(jobs_sql "select count(*) from jobs where state<>'completed'")" == 0 ]] || fail "cancellation left an unfinished Job"
for f in "$BIGDST"/*; do cmp -s "$f" "$BIG/$(basename "$f")" || fail "copied file differs: $f"; done
REMAINING=$((80 - COPIED))
# The stored plan stays as it was built; a new check shows the rest.
ax press Настройки AXButton "Проверить план" 0
wait_scope "Создать: $REMAINING" 20
ax close Настройки
ax menu Window Настройки
ax wait Настройки AXStaticText "Сценарии" 10
if ! "$DRIVER" "$APP_PID" wait Настройки AXStaticText "План сценария" 2 2>/dev/null; then
  ax select Настройки "Сценарии"
  open_plan "E2E cancel"
fi
ax press Настройки AXButton "Проверить план" 0
wait_scope "Создать: $REMAINING" 10
ax gone Настройки "*" "Выполнение пакета" 3
ax gone Настройки AXButton "Остановить после текущего файла" 3

fi

if section negative; then
regtool_build
NSRC="$TEST_ROOT/nsrc"; NDST="$TEST_ROOT/ndst"
mkdir -p "$NSRC" "$NDST"

NFC_NAME="$(printf 'caf\xc3\xa9.txt')"
NFD_NAME="$(printf 'cafe\xcc\x81.txt')"
# Byte-exact name check: ls prints names exactly as stored.
# grep reads all input (no -q), so pipefail never sees SIGPIPE from ls.
has_exact_name() { ls -1 "$1" | LC_ALL=C grep -Fx -- "$2" >/dev/null; }

step "Negative: case and Unicode name collisions are never copied over each other"
printf 'source upper\n' > "$NSRC/Report.txt"
printf 'destination lower\n' > "$NDST/report.txt"
printf 'source nfc\n' > "$NSRC/$NFC_NAME"
printf 'destination nfd\n' > "$NDST/$NFD_NAME"
printf 'plain\n' > "$NSRC/plain.txt"
to_scenario_list
create_scenario "E2E negative" "$NSRC" "$NDST"
open_plan "E2E negative"
ax wait Настройки AXStaticText "Имена отличаются только регистром"
synchronize "Создать: 1"
wait_for 20 test -f "$NDST/plain.txt" || fail "plain file was not created"
ax gone Настройки "*" "Выполнение пакета" 20
[[ "$(cat "$NDST/report.txt")" == "destination lower" ]] || fail "case collision changed the destination"
has_exact_name "$NDST" "report.txt" && ! has_exact_name "$NDST" "Report.txt" || fail "case collision renamed or added a file"
[[ "$(cat "$NDST/$NFD_NAME")" == "destination nfd" ]] || fail "Unicode collision changed the destination"
! has_exact_name "$NDST" "$NFC_NAME" || fail "Unicode collision added a second file"
ax gone Настройки AXButton "Создать копию" 3

step "Negative: a plan for a changed Scenario revision is refused"
printf 'late\n' > "$NSRC/late.txt"
NDST2="$TEST_ROOT/ndst2"; mkdir -p "$NDST2"
ax press Настройки AXButton "Проверить план" 0
ax wait Настройки AXStaticText "late.txt"
JOBS_BEFORE="$(jobs_count)"
regtool move-right-root "E2E negative" "$NDST2"
[[ "$(regtool revision "E2E negative")" == 2 ]] || fail "the second controller did not create revision 2"
ax within Настройки "late.txt" AXButton "Создать копию"
ax wait Настройки AXStaticText "Сценарий изменён после построения плана" 10
[[ ! -e "$NDST/late.txt" && ! -e "$NDST2/late.txt" ]] || fail "a stale revision wrote a file"
[[ "$(jobs_count)" == "$JOBS_BEFORE" ]] || fail "a stale revision created a Job"
ax press Настройки AXButton "Проверить план" 0
ax wait Настройки AXStaticText "Сценарий изменён (ревизия 2)" 10
ax gone Настройки AXButton "Создать копию" 3

step "Negative: overlapping Scenario folders are refused when saved"
mkdir -p "$NSRC/inner"
to_scenario_list
ax press Настройки AXButton "Создать сценарий" 0
ax wait Настройки AXTextField "Название сценария"
ax set Настройки AXTextField "Название сценария" "E2E overlap"
choose_folder 0 "$NSRC"
choose_folder 1 "$NSRC/inner"
ax press Настройки AXButton "Создать сценарий" 0
ax wait Настройки AXStaticText "Папки пересекаются" 10
[[ "$(registry_sql "select count(*) from scenarios where name='E2E overlap'")" == 0 ]] || fail "an overlapping Scenario was saved"
ax press Настройки AXButton "Назад"

step "Negative: a disabled connection blocks execution, re-enabling restores it"
VSRC="$TEST_ROOT/vsrc"; VDST="$TEST_ROOT/vdst"; mkdir -p "$VSRC" "$VDST"
printf 'vanish\n' > "$VSRC/v.txt"
to_scenario_list
create_scenario "E2E vanished" "$VSRC" "$VDST"
open_plan "E2E vanished"
ax wait Настройки AXButton "Создать копию"
JOBS_BEFORE="$(jobs_count)"
regtool local-enabled false
ax press Настройки AXButton "Создать копию"
ax wait Настройки AXStaticText "Подключение выключено или недоступно" 10
[[ ! -e "$VDST/v.txt" ]] || fail "a disabled connection wrote a file"
[[ "$(jobs_count)" == "$JOBS_BEFORE" ]] || fail "a disabled connection created a Job"
regtool local-enabled true
ax press Настройки AXButton "Проверить план" 0
ax wait Настройки AXButton "Создать копию" 10
ax press Настройки AXButton "Создать копию"
wait_for 20 cmp -s "$VSRC/v.txt" "$VDST/v.txt" || fail "re-enabled connection did not copy"

step "Negative: a vanished source folder pauses the plan, not planned as deletions"
mv "$VSRC" "$TEST_ROOT/vsrc-moved"
# After "Создать копию" the plan can already read again; then the button is off.
vanished_source_reported() {
  "$DRIVER" "$APP_PID" wait Настройки "*" "Папка сценария недоступна" 1 >/dev/null 2>&1 && return 0
  "$DRIVER" "$APP_PID" press Настройки AXButton "Проверить план" 0 >/dev/null 2>&1 || true
  "$DRIVER" "$APP_PID" wait Настройки "*" "Папка сценария недоступна" 1 >/dev/null 2>&1
}
wait_for 30 vanished_source_reported || fail "the vanished source was not reported"
ax gone Настройки AXButton "Добавить в очередь конфликтов" 2
[[ -f "$VDST/v.txt" ]] || fail "a vanished source changed the destination"
mv "$TEST_ROOT/vsrc-moved" "$VSRC"
# The paused plan continues when the folder is back.
ax wait Настройки AXStaticText "без действия" 120
ax gone Настройки "*" "Папка сценария недоступна" 5

step "Negative: concurrent changes after planning never overwrite newer data"
RL="$TEST_ROOT/race-left"; RR="$TEST_ROOT/race-right"; mkdir -p "$RL" "$RR"
printf 'shared v1\n' > "$RL/shared.txt"
to_scenario_list
create_scenario "E2E race" "$RL" "$RR" two_way
open_plan "E2E race"
synchronize "Создать: 1"
wait_for 20 test -f "$RR/shared.txt" || fail "initial two-way Create did not run"
ax gone Настройки "*" "Выполнение пакета" 20
# Create race: the plan proposes a Create, then the destination gets a file.
printf 'left new\n' > "$RL/new.txt"
ax press Настройки AXButton "Проверить план" 0
ax wait Настройки AXButton "Создать копию"
printf 'right arrived first\n' > "$RR/new.txt"
ax press Настройки AXButton "Создать копию"
ax wait Настройки AXStaticText "Файл назначения уже существует" 10
[[ "$(cat "$RR/new.txt")" == "right arrived first" ]] || fail "Create overwrote a file that appeared after planning"
# Update race: the plan proposes an Update, then the destination changes again.
printf 'shared v2 from the left side\n' > "$RL/shared.txt"
ax press Настройки AXButton "Проверить план" 0
ax wait Настройки AXButton "Заменить файл"
printf 'shared edited on the right after planning\n' > "$RR/shared.txt"
ax press Настройки AXButton "Заменить файл" 0
ax wait Настройки AXStaticText "Заменить существующий файл?"
ax alert Настройки "Заменить файл"
sleep 2
[[ "$(cat "$RR/shared.txt")" == "shared edited on the right after planning" ]] \
  || fail "a confirmed Update overwrote a destination that changed after planning"
ax wait Настройки AXStaticText "изменились после построения плана" 10
[[ "$(jobs_sql "select count(*) from jobs where state='unknown'")" == 0 ]] || fail "a refused action left an UNKNOWN Job"
fi

start_worker() {
  QADREN_TEST_BATCH_CHILD_DELAY_MS=1000 \
  "$WORKER" --socket "$DATA/worker.sock" --registry "$DATA/connections.sqlite3" --jobs "$DATA/jobs.sqlite3" \
    >>"$TEST_ROOT/worker.log" 2>&1 &
  WORKER_PID=$!
  wait_for 10 test -S "$DATA/worker.sock" || fail "Worker socket did not appear"
}
make_big_source() {
  mkdir -p "$1"
  for i in $(seq -w 1 "$2"); do dd if=/dev/urandom of="$1/f$i.bin" bs=1m count=4 2>/dev/null; done
}
file_count() { ls -1 "$1" | wc -l | tr -d ' '; }
batch_children() { registry_sql "select state, count(*) from scenario_create_batch_children c join scenario_create_batches b on b.id=c.batch_id join scenarios s on s.id=b.scenario_id where s.name='$1' group by state"; }
pending_children() { registry_sql "select count(*) from scenario_create_batch_children c join scenario_create_batches b on b.id=c.batch_id join scenarios s on s.id=b.scenario_id where s.name='$1' and c.state='pending'"; }
no_pending_children() { [[ "$(pending_children "$1")" == 0 ]]; }

if section crash; then
step "Crash: the Worker is killed during a batch and recovers after restart"
CSRC="$TEST_ROOT/csrc"; CDST="$TEST_ROOT/cdst"; mkdir -p "$CDST"
make_big_source "$CSRC" 80
to_scenario_list
create_scenario "E2E crash" "$CSRC" "$CDST"
open_plan "E2E crash"
synchronize "Создать: 80"
wait_for 30 bash -c "(( \$(ls -1 '$CDST' | wc -l) >= 3 ))" || fail "batch did not start"
kill -9 "$WORKER_PID"; wait "$WORKER_PID" 2>/dev/null || true
COPIED_AT_CRASH="$(file_count "$CDST")"
echo "   killed the Worker after $COPIED_AT_CRASH files"
# The Worker owns the batch; the panel shows that no Worker answers.
ax gone monitoring "*" "WORKER UP" 20
sleep 2
[[ "$(file_count "$CDST")" == "$COPIED_AT_CRASH" ]] || fail "files changed while the Worker was stopped"
start_worker
ax wait monitoring "*" "WORKER UP" 20
wait_for 120 no_pending_children "E2E crash" || fail "the restarted Worker did not resume the batch: $(batch_children "E2E crash")"
echo "   children after restart: $(batch_children "E2E crash" | tr '\n' ' ')"
for row in $(registry_sql "select c.relative_path||':'||c.job_id||':'||c.state from scenario_create_batch_children c join scenario_create_batches b on b.id=c.batch_id join scenarios s on s.id=b.scenario_id where s.name='E2E crash' and c.state<>'completed'"); do
  job="$(echo "$row" | cut -d: -f2)"
  echo "   unfinished child $row; job=$(jobs_sql "select state from jobs where id='$job'"); events=$(jobs_sql "select kind||'>'||state from job_events where job_id='$job' order by rowid" | tr '\n' ' '); attempts=$(jobs_sql "select status from job_attempts where job_id='$job'" | tr '\n' ' '); dest=$(ls -la "$CDST/$(echo "$row" | cut -d: -f1)" 2>&1 | awk '{print $5}')"
done
UNKNOWN_CHILDREN="$(registry_sql "select count(*) from scenario_create_batch_children c join scenario_create_batches b on b.id=c.batch_id join scenarios s on s.id=b.scenario_id where s.name='E2E crash' and c.state not in ('completed')")"
# The Worker writes up to DESTINATION_PARALLEL_EFFECTS (4) files into one
# destination at a time; only those files can be in flight at the crash.
IN_FLIGHT_LIMIT=4
(( UNKNOWN_CHILDREN <= IN_FLIGHT_LIMIT )) || fail "more than the in-flight files are unfinished after restart"
[[ "$(jobs_sql "select count(*) from jobs where state='running'")" == 0 ]] || fail "a Job stays running after restart"
HIDDEN="$(ls -A "$CDST" | grep -v '^f[0-9]*\.bin$' || true)"
[[ -z "$HIDDEN" ]] || fail "the restarted Worker left staging files of the interrupted write: $HIDDEN"
for f in "$CDST"/*; do
  name="$(basename "$f")"
  [[ "$name" == f*.bin ]] || fail "an unexpected destination entry remains after the crash: $name"
  cmp -s "$f" "$CSRC/$name" || fail "a destination file differs from its source after the crash: $name"
done
echo "   unfinished Jobs: $(jobs_sql "select id, state from jobs where state<>'completed'" | tr '\n' ' ')"
MISSING=$((80 - $(file_count "$CDST")))
(( MISSING <= IN_FLIGHT_LIMIT )) || fail "more than the in-flight files are missing after restart"
ax press Настройки AXButton "Проверить план" 0
if (( MISSING == 0 )); then
  ax wait Настройки AXStaticText "без действия" 10
  ax gone Настройки AXButton "Создать копию" 3
else
  # The interrupted files were not published. The plan offers them again as
  # new no-overwrite Creates; nothing is replayed automatically.
  wait_scope "Создать: $MISSING" 20
fi
fi

if section lifecycle; then
LSRC="$TEST_ROOT/lsrc"; LDST="$TEST_ROOT/ldst"; mkdir -p "$LDST"
make_big_source "$LSRC" 80
regtool_build
to_scenario_list
create_scenario "E2E lifecycle" "$LSRC" "$LDST"

step "Lifecycle: This Mac offers no removal"
# D-020: the single This Mac connection always exists. Rust tests cover the
# Registry refusal to remove a connection that a Scenario uses.
ax select Настройки "Подключения"
ax wait Настройки AXTextField "Этот Mac"
ax within-gone Настройки "Этот Mac" AXButton "Удалить подключение"
[[ "$(registry_sql "select count(*) from storage_connections where adapter='local_filesystem' and enabled=1")" == 1 ]] \
  || fail "This Mac is missing or disabled"

step "Lifecycle: disabling the connection during a batch stops new files"
to_scenario_list
open_plan "E2E lifecycle"
synchronize "Создать: 80"
wait_for 30 bash -c "(( \$(ls -1 '$LDST' | wc -l) >= 2 ))" || fail "batch did not start"
UNKNOWN_BEFORE="$(jobs_sql "select count(*) from jobs where state='unknown'")"
regtool local-enabled false
# "Repeat until success" is on by default. A disabled connection is then a
# temporary error before the write: each remaining file waits for a retry.
only_retry_waiting() {
  [[ "$(registry_sql "select count(*) from scenario_create_batch_children c join scenario_create_batches b on b.id=c.batch_id join scenarios s on s.id=b.scenario_id where s.name='$1' and c.state<>'completed' and coalesce(c.last_error,'')<>'local_connection_unavailable'")" == 0 ]]
}
wait_for 120 only_retry_waiting "E2E lifecycle" || fail "the batch did not stop after disable: $(batch_children "E2E lifecycle")"
AT_DISABLE="$(file_count "$LDST")"
echo "   children: $(batch_children "E2E lifecycle" | tr '\n' ' ')"
(( AT_DISABLE < 80 )) || fail "files were still copied after the connection was disabled"
[[ "$(jobs_sql "select count(*) from jobs where state='running'")" == 0 \
   && "$(jobs_sql "select count(*) from jobs where state='unknown'")" == "$UNKNOWN_BEFORE" ]] \
  || fail "disable left a running or new UNKNOWN Job: $(jobs_sql "select id, state from jobs where state in ('running','unknown')" | tr '\n' ' ')"
for f in "$LDST"/*; do cmp -s "$f" "$LSRC/$(basename "$f")" || fail "partial file after disable: $f"; done
ax wait Настройки AXStaticText "Ждут автоматического повтора: $((80 - AT_DISABLE))" 20
sleep 3
[[ "$(file_count "$LDST")" == "$AT_DISABLE" ]] || fail "a file was copied while the connection was disabled"

step "Lifecycle: stopping the waiting batch, then re-enabling, offers the rest again"
ax press Настройки AXButton "Остановить после текущего файла"
ax gone Настройки "*" "Выполнение пакета" 60
ax wait Настройки AXStaticText "Пакет остановлен по запросу: создано $AT_DISABLE из 80" 10
regtool local-enabled true
# The stop starts a new plan check; press again when that check ends.
wait_for 60 "$DRIVER" "$APP_PID" press Настройки AXButton "Проверить план" 0 2>/dev/null \
  || fail "the plan check did not end after the stop"
wait_scope "Создать: $((80 - AT_DISABLE))" 60
fi

if section links; then
step "Links: symbolic links and special files are skipped and disclosed"
KSRC="$TEST_ROOT/ksrc"; KDST="$TEST_ROOT/kdst"; mkdir -p "$KSRC" "$KDST"
printf 'keep\n' > "$KSRC/keep.txt"
ln -s keep.txt "$KSRC/link.txt"
ln -s /private/tmp "$KSRC/outside-dir"
mkfifo "$KSRC/pipe"
to_scenario_list
create_scenario "E2E links" "$KSRC" "$KDST"
open_plan "E2E links"
ax wait Настройки AXStaticText "Пропущено объектов, которые QADREN не синхронизирует" 10
ax wait Настройки AXStaticText "в источнике 3, в назначении 0" 5
synchronize "Создать: 1"
wait_for 20 test -f "$KDST/keep.txt" || fail "the regular file was not copied"
ax gone Настройки "*" "Выполнение пакета" 20
[[ "$(ls -A "$KDST")" == "keep.txt" ]] || fail "a link or special file reached the destination: $(ls -A "$KDST" | tr '\n' ' ')"

step "Links: a confirmed file replaced by a link is not planned as a deletion"
rm "$KSRC/keep.txt"
ln -s /etc/hosts "$KSRC/keep.txt"
ax press Настройки AXButton "Проверить план" 0
ax wait Настройки AXStaticText "символическая ссылка или специальный файл" 10
ax gone Настройки AXButton "Добавить в очередь конфликтов" 2
ax gone Настройки AXButton "Создать копию" 2
[[ "$(cat "$KDST/keep.txt")" == "keep" ]] || fail "the destination file changed"
fi

# File Provider compatibility. Runs only when E2E_SECTIONS names it and
# FP_SOURCE points to an owner-approved provider folder with evicted
# (dataless) files; FP_ORIG holds local copies of the same bytes. The
# caller owns and removes FP_SOURCE; this section writes only to TEST_ROOT.
if [[ " ${E2E_SECTIONS:-} " == *" fileprovider "* ]]; then
step "File Provider: a metadata plan does not download, a Create reads the placeholder"
[[ -d "${FP_SOURCE:-}" && -d "${FP_ORIG:-}" ]] || fail "set FP_SOURCE and FP_ORIG for the fileprovider section"
dataless_count() { find "$FP_SOURCE" -type f -flags +dataless | wc -l | tr -d ' '; }
TOTAL="$(find "$FP_SOURCE" -type f | wc -l | tr -d ' ')"
[[ "$(dataless_count)" == "$TOTAL" ]] || fail "FP_SOURCE files must be evicted placeholders before the test"
FPDST="$TEST_ROOT/fpdst"; mkdir -p "$FPDST"
to_scenario_list
create_scenario "E2E file provider" "$FP_SOURCE" "$FPDST"
open_plan "E2E file provider"
wait_scope "Создать: $TOTAL" 20
[[ "$(dataless_count)" == "$TOTAL" ]] || fail "the metadata plan downloaded provider content"
ax press Настройки AXButton "Синхронизировать"
ax gone Настройки "*" "Выполнение пакета" 180
(cd "$FP_ORIG" && find . -type f) | while read -r f; do
  cmp -s "$FP_ORIG/$f" "$FPDST/$f" || fail "provider file was not copied exactly: $f"
done
FP_SCENARIO="$(registry_sql "select id from scenarios where name='E2E file provider'")"
[[ "$(jobs_sql "select count(*) from jobs where scenario_id='$FP_SCENARIO' and state='completed'")" == "$TOTAL" ]] \
  || { grep "qadren-worker:" "$TEST_ROOT/worker.log" >&2 || true
       fail "provider Jobs: $(jobs_sql "select id, state from jobs where scenario_id='$FP_SCENARIO'" | tr '\n' ' ')"; }
ax press Настройки AXButton "Проверить план" 0
ax wait Настройки AXStaticText "без действия" 20
ax gone Настройки AXButton "Создать копию" 3
# Evict the sources again. A download or eviction is not a content change,
# so the confirmed baseline must stay valid.
if command -v brctl >/dev/null; then
  (cd "$FP_SOURCE" && find . -type f | while read -r f; do brctl evict "$f" >/dev/null 2>&1 || true; done)
  wait_for 30 bash -c "[[ \$(find '$FP_SOURCE' -type f -flags +dataless | wc -l | tr -d ' ') == $TOTAL ]]" \
    || fail "provider files could not be evicted again"
  ax press Настройки AXButton "Проверить план" 0
  ax wait Настройки AXStaticText "без действия" 20
  ax gone Настройки AXStaticText "изменён" 3
  ax gone Настройки AXButton "Заменить файл" 2
  [[ "$(dataless_count)" == "$TOTAL" ]] || fail "the plan after eviction downloaded provider content"
fi
fi


# Scheduled execution. Opt-in: every slot needs real wall-clock time, so the
# section takes about 8 minutes. Run it with E2E_SECTIONS=schedule.
WEEKDAYS=(Понедельник Вторник Среда Четверг Пятница Суббота Воскресенье)
open_schedules() {
  to_scenario_list
  ax within Настройки "$1" AXButton "Расписания"
  ax wait Настройки AXButton "Добавить расписание"
}
# Add a weekly slot for today about 75 s from now, then return its minute.
add_next_slot() {
  ax date Настройки 0 75 >/dev/null
  local today="${WEEKDAYS[$(( $(date +%u) - 1 ))]}"
  local current
  current="$("$DRIVER" "$APP_PID" dump Настройки | grep -oE 'AXPopUpButton (Понедельник|Вторник|Среда|Четверг|Пятница|Суббота|Воскресенье)' | head -1 | awk '{print $2}')"
  [[ "$current" == "$today" ]] || ax pick Настройки "$current" 0 "$today"
  sleep 2
  ax press Настройки AXButton "Добавить расписание"
  sleep 1
}

if [[ " ${E2E_SECTIONS:-} " == *" schedule "* ]]; then
step "Schedule: a slot runs a safe Create without the Settings window"
regtool_build
SSRC="$TEST_ROOT/ssrc"; SDST="$TEST_ROOT/sdst"; mkdir -p "$SSRC" "$SDST"
printf 'update me\n' > "$SSRC/u.txt"
to_scenario_list
create_scenario "E2E schedule" "$SSRC" "$SDST"
open_plan "E2E schedule"
synchronize "Создать: 1"
wait_for 20 test -f "$SDST/u.txt" || fail "initial Create did not run"
printf 'source changed for the schedule\n' > "$SSRC/u.txt"
printf 'scheduled new\n' > "$SSRC/new.txt"
JOBS_BEFORE="$(jobs_count)"
open_schedules "E2E schedule"
add_next_slot
ax close Настройки
wait_for 240 test -f "$SDST/new.txt" || fail "the scheduled slot did not create the new file"
cmp -s "$SSRC/new.txt" "$SDST/new.txt" || fail "scheduled Create bytes differ"
sleep 3
[[ "$(cat "$SDST/u.txt")" == "update me" ]] || fail "a scheduled run replaced a file without a decision"
WAITING="$(jobs_sql "select count(*) from jobs where state='waiting_for_decision'")"
(( WAITING >= 1 )) || fail "the scheduled replacement is not waiting for a decision: $(jobs_sql "select id, state from jobs" | tail -5 | tr '\n' ' ')"
ax wait monitoring AXStaticText "Требует решения" 15

step "Schedule: the waiting decision is found and resolved in Settings"
ax menu Window Настройки
ax wait Настройки AXStaticText "Сценарии" 10
to_scenario_list
open_plan "E2E schedule"
ax wait Настройки AXStaticText "Альтернативная очередь конфликтов" 15
ax within Настройки "u.txt" AXButton "Заменить из источника"
ax wait Настройки AXButton "Выполнить замену из источника" 10
ax press Настройки AXButton "Выполнить замену из источника"
ax wait Настройки AXStaticText "Выполнить решение конфликта?"
ax alert Настройки "Заменить файл"
wait_for 20 cmp -s "$SSRC/u.txt" "$SDST/u.txt" || fail "the confirmed scheduled decision did not replace the file"
wait_for 20 bash -c "[[ \$(sqlite3 '$DATA/jobs.sqlite3' \"select count(*) from jobs where state='waiting_for_decision'\") == 0 ]]" \
  || fail "the schedule coordinator still waits after the decision: $(jobs_sql "select id, state from jobs where state='waiting_for_decision'" | tr '\n' ' ')"

step "Schedule: a paused Scenario does not run its slot, also after resume"
printf 'paused new\n' > "$SSRC/paused.txt"
open_schedules "E2E schedule"
ax toggle Настройки "Приостановить автоматические триггеры"
sleep 1
[[ "$(registry_sql "select locally_paused from scenario_automation where scenario_id=(select id from scenarios where name='E2E schedule')")" == 1 ]] \
  || fail "the pause switch did not save the paused state"
add_next_slot
ax close Настройки
sleep 150
[[ ! -e "$SDST/paused.txt" ]] || fail "a paused Scenario ran its slot"
ax menu Window Настройки
ax wait Настройки AXStaticText "Сценарии" 10
open_schedules "E2E schedule"
ax toggle Настройки "Приостановить автоматические триггеры"
sleep 70
[[ ! -e "$SDST/paused.txt" ]] || fail "a slot missed while paused ran after resume"

step "Schedule: a two-way slot missed while the Worker is stopped runs once after restart"
TL="$TEST_ROOT/sched-left"; TR="$TEST_ROOT/sched-right"; mkdir -p "$TL" "$TR"
printf 'from the left\n' > "$TL/left-new.txt"
printf 'from the right\n' > "$TR/right-new.txt"
to_scenario_list
create_scenario "E2E schedule two-way" "$TL" "$TR" two_way
open_schedules "E2E schedule two-way"
add_next_slot
ax close Настройки
kill "$WORKER_PID"; wait "$WORKER_PID" 2>/dev/null || true
sleep 100
[[ ! -e "$TR/left-new.txt" && ! -e "$TL/right-new.txt" ]] || fail "files changed while the Worker was stopped"
start_worker
wait_for 150 bash -c "[[ -f '$TR/left-new.txt' && -f '$TL/right-new.txt' ]]" \
  || fail "the missed two-way slot did not run after the Worker restart"
cmp -s "$TL/left-new.txt" "$TR/left-new.txt" && cmp -s "$TR/right-new.txt" "$TL/right-new.txt" \
  || fail "two-way scheduled bytes differ"
TW_ID="$(registry_sql "select id from scenarios where name='E2E schedule two-way'")"
sleep 65
COORDINATORS="$(jobs_sql "select count(*) from jobs where scenario_id='$TW_ID' and id like 'schedule-%' and id not like 'schedule-copy-%'")"
[[ "$COORDINATORS" == 1 ]] || fail "the missed slot ran $COORDINATORS times: $(jobs_sql "select id, state from jobs where scenario_id='$TW_ID'" | tr '\n' ' ')"
[[ "$(jobs_sql "select count(*) from jobs where scenario_id='$TW_ID' and state<>'completed'")" == 0 ]] \
  || fail "a two-way scheduled Job did not complete: $(jobs_sql "select id, state from jobs where scenario_id='$TW_ID'" | tr '\n' ' ')"
ax menu Window Настройки
ax wait Настройки AXStaticText "Сценарии" 10
open_schedules "E2E schedule"

step "Schedule: a disabled connection fails the slot before any effect"
add_next_slot
regtool local-enabled false
UNKNOWN_BEFORE="$(jobs_sql "select count(*) from jobs where state='unknown'")"
FAILED_BEFORE="$(jobs_sql "select count(*) from jobs where state='failed'")"
wait_for 240 bash -c "(( \$(sqlite3 '$DATA/jobs.sqlite3' \"select count(*) from jobs where state='failed'\") > $FAILED_BEFORE ))" \
  || fail "the slot with a disabled connection did not settle as failed"
[[ ! -e "$SDST/paused.txt" ]] || fail "a disabled connection wrote a file"
[[ "$(jobs_sql "select count(*) from jobs where state='unknown'")" == "$UNKNOWN_BEFORE" ]] || fail "a disabled connection left an UNKNOWN Job"
[[ "$(jobs_sql "select count(*) from jobs where state='running'")" == 0 ]] || fail "a Job stays running"
regtool local-enabled true
fi

if section browser; then
step "Browser: deep folders and a long name are selectable in separate branches; a hidden file goes with its folder"
BSRC="$TEST_ROOT/bsrc"; BDST="$TEST_ROOT/bdst"; mkdir -p "$BDST"
DEEP="l01/l02/l03/l04/l05/l06/l07/l08/l09/l10/l11/l12"
LONG="long-$(printf 'x%.0s' $(seq 1 170)).txt"
mkdir -p "$BSRC/$DEEP/box" "$BSRC/other"
printf 'long\n' > "$BSRC/$DEEP/$LONG"
printf 'hidden\n' > "$BSRC/$DEEP/box/.hidden-note.txt"
printf 'box\n' > "$BSRC/$DEEP/box/b.txt"
printf 'not selected\n' > "$BSRC/$DEEP/skip.txt"
printf 'other\n' > "$BSRC/other/o.txt"
printf 'sibling\n' > "$BSRC/sibling.txt"
to_scenario_list
ax press Настройки AXButton "Создать сценарий" 0
ax wait Настройки AXTextField "Название сценария"
ax set Настройки AXTextField "Название сценария" "E2E browser"
choose_folder 0 "$BSRC"
# Open each level through its row, without a typed path.
for level in ${DEEP//\// }; do
  ax within Настройки "$level" AXButton "Открыть"
  ax wait Настройки AXButton "$level" 10
done
ax wait Настройки AXStaticText "$LONG" 10
ax press Настройки AXCheckBox "Выбрать $LONG"
ax press Настройки AXCheckBox "Выбрать box"
# Back to the root; a long path folds its first crumbs into "…". The
# selection stays.
ax press Настройки AXButton "Показать корень" 0
ax wait Настройки AXCheckBox "Выбрать other" 10
ax press Настройки AXCheckBox "Выбрать other"
choose_folder 1 "$BDST"
ax press Настройки AXButton "Создать сценарий" 0
ax wait Настройки AXButton "Подтвердить и сохранить" 5
ax press Настройки AXButton "Подтвердить и сохранить"
ax gone Настройки AXTextField "Название сценария" 10
ax wait Настройки AXStaticText "E2E browser"
B_ID="$(registry_sql "select id from scenarios where name='E2E browser'")"
B_SELECTED="$(registry_sql "select relative_path from scenario_revision_selection where scenario_id='$B_ID' order by relative_path" | tr '\n' '|')"
[[ "$B_SELECTED" == "$DEEP/box|$DEEP/$LONG|other|" ]] || fail "the revision has another selection: $B_SELECTED"
open_plan "E2E browser"
synchronize "Создать: 4"
wait_for 20 test -f "$BDST/$DEEP/$LONG" || fail "the file with a long name was not copied"
wait_for 20 test -f "$BDST/$DEEP/box/.hidden-note.txt" || fail "the hidden file in a selected folder was not copied"
wait_for 20 test -f "$BDST/other/o.txt" || fail "the selected folder was not copied"
ax gone Настройки "*" "Выполнение пакета" 20
[[ ! -e "$BDST/sibling.txt" && ! -e "$BDST/$DEEP/skip.txt" ]] || fail "an object outside the selection was copied"
fi

echo "Settings native E2E passed"

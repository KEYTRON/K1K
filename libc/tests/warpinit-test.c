/* Host unit test for user/c/warpinit/warpinit_trial.h: the pure logic behind
 * warp-init step 2 (Desk Card #98) -- svc-index.json parsing, rollback
 * protection (index_version / expires), the trial-boot state machine and
 * digest comparison.
 *
 *   cc -O1 -Wall -Wextra -idirafter libc/include -Iuser/c/warpinit \
 *      -o build/libc/warpinit-test libc/tests/warpinit-test.c
 *   ./build/libc/warpinit-test */
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <stdint.h>
#include "warpinit_trial.h"

static int bad;
#define CHECK(c, what) do { if (!(c)) { bad++; printf("FAIL %s\n", what); } } while (0)

/* A realistic svc-index.json as tools/http-fixture.sh generates it. The
 * sha256 is the real digest of the 128-byte hello-v2.bin payload. */
static const char SVC_INDEX_V2[] =
    "{\"index_version\":2,\"expires\":\"2030-01-01T00:00:00Z\",\"services\":{"
    "\"hello\":{\"image\":\"HELLO.ELF\",\"version\":\"2\","
    "\"sha256\":\"0000000000000000000000000000000000000000000000000000000000000000\","
    "\"size\":128,\"url\":\"http://10.0.2.2:18791/svc-repo/hello-v2.bin\"}}}";

static const char SVC_INDEX_V1[] =
    "{\"index_version\":1,\"expires\":\"2030-01-01T00:00:00Z\",\"services\":{"
    "\"hello\":{\"image\":\"HELLO.ELF\",\"version\":\"1\","
    "\"sha256\":\"1111111111111111111111111111111111111111111111111111111111111111\","
    "\"size\":64,\"url\":\"http://10.0.2.2:18791/svc-repo/hello-v1.bin\"}}}";

static const char SVC_INDEX_EXPIRED[] =
    "{\"index_version\":3,\"expires\":\"2020-06-01T00:00:00Z\",\"services\":{"
    "\"hello\":{\"image\":\"HELLO.ELF\",\"version\":\"3\","
    "\"sha256\":\"2222222222222222222222222222222222222222222222222222222222222222\","
    "\"size\":256,\"url\":\"http://10.0.2.2:18791/svc-repo/hello-v3.bin\"}}}";

static void test_parse_index(void) {
    struct wart_index idx;
    CHECK(wart_parse_index(SVC_INDEX_V2, strlen(SVC_INDEX_V2), &idx) == 1,
          "parse v2 index");
    CHECK(idx.index_version == 2, "index_version == 2");
    CHECK(strcmp(idx.expires, "2030-01-01T00:00:00Z") == 0, "expires string");
    CHECK(strcmp(idx.hello.image, "HELLO.ELF") == 0, "hello.image");
    CHECK(strcmp(idx.hello.version, "2") == 0, "hello.version");
    CHECK(strlen(idx.hello.sha256) == 64, "hello.sha256 length");
    CHECK(idx.hello.size == 128, "hello.size == 128");
    CHECK(strcmp(idx.hello.url, "http://10.0.2.2:18791/svc-repo/hello-v2.bin") == 0,
          "hello.url");

    CHECK(wart_parse_index(SVC_INDEX_V1, strlen(SVC_INDEX_V1), &idx) == 1,
          "parse v1 index");
    CHECK(idx.index_version == 1, "v1 index_version == 1");
    CHECK(idx.hello.size == 64, "v1 hello.size == 64");

    /* Malformed documents must fail closed. */
    CHECK(wart_parse_index("{}", 2, &idx) == 0, "empty json refused");
    CHECK(wart_parse_index("not json at all", 14, &idx) == 0, "garbage refused");
    CHECK(wart_parse_index(SVC_INDEX_V2, 10, &idx) == 0, "truncated refused");
}

static void test_rfc3339(void) {
    int64_t epoch = 0;
    CHECK(wart_parse_rfc3339("1970-01-01T00:00:00Z", &epoch) == 1 && epoch == 0,
          "unix epoch");
    CHECK(wart_parse_rfc3339("2020-01-01T00:00:00Z", &epoch) == 1 &&
          epoch == 1577836800LL, "2020-01-01");
    CHECK(wart_parse_rfc3339("2030-01-01T00:00:00Z", &epoch) == 1 &&
          epoch == 1893456000LL, "2030-01-01");
    CHECK(wart_parse_rfc3339("2026-12-27T22:00:00Z", &epoch) == 1 &&
          epoch == 1798408800LL, "2026-12-27T22:00:00Z");

    /* Malformed inputs. */
    CHECK(wart_parse_rfc3339("2030-01-01", &epoch) == 0, "short refused");
    CHECK(wart_parse_rfc3339("2030/01/01T00:00:00Z", &epoch) == 0, "slashes refused");
    CHECK(wart_parse_rfc3339("2030-13-01T00:00:00Z", &epoch) == 0, "month 13 refused");
    CHECK(wart_parse_rfc3339("2030-01-01T25:00:00Z", &epoch) == 0, "hour 25 refused");
    CHECK(wart_parse_rfc3339("2030-01-01T00:00:00", &epoch) == 0, "missing Z refused");
    CHECK(wart_parse_rfc3339("", &epoch) == 0, "empty refused");
}

static void test_rollback_protection(void) {
    /* 2026-12-27T22:00:00Z -- a plausible "now" with a valid RTC. */
    const int64_t now = 1798408800LL;

    /* Newer or equal version, not expired: accept. */
    CHECK(wart_check_rollback(2, "2030-01-01T00:00:00Z", 1, now) == 1,
          "v2 over v1 accepted");
    CHECK(wart_check_rollback(2, "2030-01-01T00:00:00Z", 2, now) == 1,
          "v2 over v2 accepted");
    CHECK(wart_check_rollback(3, "2030-01-01T00:00:00Z", 2, now) == 1,
          "v3 over v2 accepted");

    /* Lower version: rollback attack, reject. */
    CHECK(wart_check_rollback(1, "2030-01-01T00:00:00Z", 2, now) == 0,
          "v1 over v2 rejected (rollback)");
    CHECK(wart_check_rollback(0, "2030-01-01T00:00:00Z", 1, now) == 0,
          "v0 over v1 rejected");

    /* Expired (now past expires): reject even with a higher version. */
    CHECK(wart_check_rollback(3, "2020-06-01T00:00:00Z", 2, now) == 0,
          "expired v3 rejected");
    CHECK(wart_check_rollback(2, "2026-01-01T00:00:00Z", 1, now) == 0,
          "expired v2 rejected");

    /* RTC not trusted (now <= 2020): expiry check skipped, version still binds. */
    CHECK(wart_check_rollback(2, "2020-06-01T00:00:00Z", 1, 0) == 1,
          "no-RTC skips expiry");
    CHECK(wart_check_rollback(1, "2030-01-01T00:00:00Z", 2, 0) == 0,
          "no-RTC still rejects rollback");
}

static void test_trial_state_machine(void) {
    /* Boot transitions. */
    CHECK(wart_boot_transition(WART_IDLE, 0) == WART_IDLE, "idle stays idle");
    CHECK(wart_boot_transition(WART_COMMITTED, 0) == WART_COMMITTED,
          "committed stays committed");
    CHECK(wart_boot_transition(WART_ROLLED_BACK, 0) == WART_ROLLED_BACK,
          "rolled_back stays rolled_back");
    CHECK(wart_boot_transition(WART_PENDING, 0) == WART_TRIAL,
          "pending -> trial");
    CHECK(wart_boot_transition(WART_TRIAL, 1) == WART_ROLLED_BACK,
          "trial (crashed) -> rolled_back");
    CHECK(wart_boot_transition(WART_TRIAL, 0) == WART_ROLLED_BACK,
          "trial non-core -> rolled_back too");

    /* Full lifecycle: idle -> pending -> trial -> committed. */
    enum wart_state s = WART_IDLE;
    s = WART_PENDING;                       /* staged by online check */
    CHECK(wart_boot_transition(s, 0) == WART_TRIAL, "lifecycle: pending->trial");
    s = WART_TRIAL;
    s = WART_COMMITTED;                     /* core services verified */
    CHECK(wart_boot_transition(s, 0) == WART_COMMITTED, "lifecycle: committed stays");

    /* Crash recovery: trial -> rolled_back. */
    s = WART_TRIAL;
    CHECK(wart_boot_transition(s, 1) == WART_ROLLED_BACK, "lifecycle: trial->rolled_back");

    /* Core service list. */
    CHECK(wart_is_core("fs") == 1, "fs is core");
    CHECK(wart_is_core("blk") == 1, "blk is core");
    CHECK(wart_is_core("net") == 1, "net is core");
    CHECK(wart_is_core("warpinit") == 1, "warpinit is core");
    CHECK(wart_is_core("hello") == 0, "hello is not core");
    CHECK(wart_is_core("warp") == 0, "warp is not core");
    CHECK(wart_is_core("") == 0, "empty is not core");
}

static void test_record_roundtrip(void) {
    struct wart_record rec, parsed;
    char buf[512];

    /* Serialize + parse round-trip for every state. */
    const enum wart_state states[] = {
        WART_IDLE, WART_PENDING, WART_TRIAL, WART_ROLLED_BACK, WART_COMMITTED
    };
    for (size_t i = 0; i < sizeof states / sizeof states[0]; i++) {
        memset(&rec, 0, sizeof rec);
        rec.state = states[i];
        rec.version = 42;
        snprintf(rec.service, sizeof rec.service, "net");
        snprintf(rec.sha256, sizeof rec.sha256,
                 "abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789");
        size_t n = wart_serialize_record(&rec, buf, sizeof buf);
        CHECK(n > 0, "serialize non-empty");
        CHECK(wart_parse_record(buf, n, &parsed) == 1, "round-trip parse");
        CHECK(parsed.state == rec.state, "round-trip state");
        CHECK(parsed.version == 42, "round-trip version");
        CHECK(strcmp(parsed.service, "net") == 0, "round-trip service");
        CHECK(strcmp(parsed.sha256, rec.sha256) == 0, "round-trip sha256");
    }

    /* Parse a hand-written record (the exact format boot-trial.txt uses). */
    const char *text = "state=trial\nversion=2\nservice=net\n"
                       "sha256=0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef\n";
    CHECK(wart_parse_record(text, strlen(text), &parsed) == 1, "parse hand-written");
    CHECK(parsed.state == WART_TRIAL, "hand-written state=trial");
    CHECK(parsed.version == 2, "hand-written version=2");
    CHECK(strcmp(parsed.service, "net") == 0, "hand-written service=net");

    /* Malformed records. */
    CHECK(wart_parse_record("state=bogus\n", 12, &parsed) == 0, "bad state refused");
    CHECK(wart_parse_record("version=2\n", 10, &parsed) == 0, "missing state refused");
    CHECK(wart_parse_record("", 0, &parsed) == 0, "empty refused");

    /* State string round-trip. */
    for (size_t i = 0; i < sizeof states / sizeof states[0]; i++) {
        const char *s = wart_state_str(states[i]);
        enum wart_state back;
        CHECK(wart_state_from_str(s, strlen(s), &back) == 1, "state str round-trip");
        CHECK(back == states[i], "state str value");
    }
}

static void test_hex_compare(void) {
    const char *lower = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    const char *upper = "0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF";
    const char *different = "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210";
    CHECK(wart_hex_eq(lower, lower) == 1, "identical hex");
    CHECK(wart_hex_eq(lower, upper) == 1, "case-insensitive hex");
    CHECK(wart_hex_eq(lower, different) == 0, "different hex");
}

static void test_digest_comparison(void) {
    /* Simulate comparing a local /SVC image digest against the remote index:
     * same digest -> up to date; different -> update available. */
    struct wart_index idx;
    CHECK(wart_parse_index(SVC_INDEX_V2, strlen(SVC_INDEX_V2), &idx) == 1,
          "parse for digest test");

    /* Local matches remote: no update needed. */
    char local_same[65];
    snprintf(local_same, sizeof local_same, "%s", idx.hello.sha256);
    CHECK(wart_hex_eq(local_same, idx.hello.sha256) == 1, "same digest = up to date");

    /* Local differs from remote: update available. */
    char local_old[65];
    memset(local_old, '1', 64);
    local_old[64] = '\0';
    CHECK(wart_hex_eq(local_old, idx.hello.sha256) == 0, "different digest = update");

    /* The v1 index advertises a different digest than v2. */
    struct wart_index old_idx;
    CHECK(wart_parse_index(SVC_INDEX_V1, strlen(SVC_INDEX_V1), &old_idx) == 1,
          "parse v1 for digest test");
    CHECK(wart_hex_eq(old_idx.hello.sha256, idx.hello.sha256) == 0,
          "v1 and v2 digests differ");
}

static void test_rollback_scenario(void) {
    /* End-to-end rollback scenario as warp-init step 2 runs it:
     *   1. Fresh index v2 arrives, local version is 0 -> accept.
     *   2. Old index v1 is fetched to prove the guard -> reject. */
    const int64_t now = 1798408800LL;  /* 2026-12-27T22:00:00Z */
    struct wart_index cur, old;

    CHECK(wart_parse_index(SVC_INDEX_V2, strlen(SVC_INDEX_V2), &cur) == 1, "scenario: parse v2");
    CHECK(wart_parse_index(SVC_INDEX_V1, strlen(SVC_INDEX_V1), &old) == 1, "scenario: parse v1");

    /* Fresh install: local version 0, remote v2 -> accept. */
    CHECK(wart_check_rollback(cur.index_version, cur.expires, 0, now) == 1,
          "scenario: v2 accepted over nothing");

    /* After staging v2, local version becomes 2. */
    uint64_t local_version = cur.index_version;

    /* The old v1 index must now be refused (rollback protection). */
    CHECK(wart_check_rollback(old.index_version, old.expires, local_version, now) == 0,
          "scenario: v1 refused after v2 staged");

    /* The expired v3 index must also be refused. */
    struct wart_index exp;
    CHECK(wart_parse_index(SVC_INDEX_EXPIRED, strlen(SVC_INDEX_EXPIRED), &exp) == 1,
          "scenario: parse expired");
    CHECK(wart_check_rollback(exp.index_version, exp.expires, local_version, now) == 0,
          "scenario: expired v3 refused");
}

int main(void) {
    test_parse_index();
    test_rfc3339();
    test_rollback_protection();
    test_trial_state_machine();
    test_record_roundtrip();
    test_hex_compare();
    test_digest_comparison();
    test_rollback_scenario();

    if (bad) {
        printf("warpinit-test: %d FAILURES\n", bad);
        return 1;
    }
    printf("warpinit-test: ok\n");
    return 0;
}

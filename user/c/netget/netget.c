/* netget - fetches a file over plain HTTP and over HTTPS from the host.
 *
 * The first goes through the TCP calls of the C library (k1kc_net_*); the
 * second runs BearSSL on top of the same calls. The server certificate is the
 * test-only one in tools/testcert, pinned by its public key: there is no clock
 * and no trust store on K1K yet, so there is nothing to validate a chain with. */
#include <stdio.h>
#include <string.h>
#include <stdlib.h>
#include <k1k.h>
#include <errno.h>
#include <unistd.h>
#include <sys/socket.h>
#include <netinet/in.h>
#include <arpa/inet.h>
#include <curl/curl.h>
#include "bearssl.h"

#define HOST_IP 0x0A000202u /* 10.0.2.2, the host as QEMU's network shows it */

/* P-256 public key of tools/testcert/cert.pem (uncompressed point). */
static const unsigned char PINNED_Q[65] = { 0x04, 0x3b, 0xf1, 0x0d, 0xfa, 0x1e, 0x13, 0xa4, 0x11, 0x49, 0x23, 0x37, 0xf0, 0x39, 0x6d, 0xc2, 0xac, 0x2b, 0x93, 0x68, 0xa1, 0x85, 0xfb, 0x55, 0xb1, 0x66, 0x54, 0x23, 0xf6, 0xfb, 0xf3, 0x3d, 0x2c, 0x9f, 0x73, 0xa9, 0xc6, 0x60, 0xe9, 0x63, 0x50, 0xb1, 0x44, 0x01, 0xb8, 0x94, 0xce, 0xbe, 0x26, 0x3a, 0x44, 0xf0, 0x79, 0x3e, 0x3f, 0x34, 0x11, 0x93, 0xd5, 0xd0, 0x09, 0xab, 0xe1, 0xdd, 0x9c };

static unsigned char body[4096];
static unsigned char iobuf[BR_SSL_BUFSIZE_BIDI];

static const char *request(int tls) {
    return tls ? "GET /k1k-net.txt HTTP/1.0\r\nHost: k1k-test\r\nConnection: close\r\n\r\n"
               : "GET /k1k-net.txt HTTP/1.0\r\nHost: 10.0.2.2\r\nConnection: close\r\n\r\n";
}

/* A response is good if it is a 200 and the body holds the marker. */
static int check(const char *what, size_t n) {
    body[n < sizeof body ? n : sizeof body - 1] = 0;
    char *eol = strchr((char *)body, '\r');
    if (eol) *eol = 0;
    int ok = strstr((char *)body, " 200") != NULL;
    if (eol) *eol = '\r';
    ok = ok && strstr((char *)body, "K1K-NET-OK") != NULL;
    printf("netget: %s: %u bytes, %s\n", what, (unsigned)n, ok ? "200 and the marker" : "unexpected response");
    return ok;
}

static int plain(void) {
    int c = k1kc_net_connect(HOST_IP, 18791);
    if (c != 0) {
        printf("netget: http: connect failed (%d)\n", c);
        return 0;
    }
    const char *req = request(0);
    if (k1kc_net_send(req, strlen(req)) < 0) return 0;
    size_t n = 0;
    for (;;) {
        long r = k1kc_net_recv(body + n, sizeof body - 1 - n);
        if (r <= 0) break;
        n += (size_t)r;
    }
    k1kc_net_close();
    return check("http", n);
}

static int low_read(void *ctx, unsigned char *data, size_t len) {
    (void)ctx;
    long r = k1kc_net_recv(data, len);
    return r > 0 ? (int)r : -1;
}

static int low_write(void *ctx, const unsigned char *data, size_t len) {
    (void)ctx;
    long r = k1kc_net_send(data, len);
    return r > 0 ? (int)r : -1;
}

static int secure(void) {
    static br_ssl_client_context sc;
    static br_x509_minimal_context xc;
    static br_x509_knownkey_context pin;
    static br_sslio_context ioc;
    unsigned char seed[32];

    int c = k1kc_net_connect(HOST_IP, 18792);
    if (c != 0) {
        printf("netget: https: connect failed (%d)\n", c);
        return 0;
    }
    br_ssl_client_init_full(&sc, &xc, NULL, 0);
    br_ec_public_key pk = { BR_EC_secp256r1, (unsigned char *)PINNED_Q, sizeof PINNED_Q };
    br_x509_knownkey_init_ec(&pin, &pk, BR_KEYTYPE_SIGN);
    br_ssl_engine_set_x509(&sc.eng, &pin.vtable);
    br_ssl_engine_set_buffer(&sc.eng, iobuf, sizeof iobuf, 1);
    k1kc_entropy(seed, sizeof seed);
    br_ssl_engine_inject_entropy(&sc.eng, seed, sizeof seed);
    br_ssl_client_reset(&sc, "k1k-test", 0);
    br_sslio_init(&ioc, &sc.eng, low_read, NULL, low_write, NULL);

    const char *req = request(1);
    if (br_sslio_write_all(&ioc, req, strlen(req)) < 0 || br_sslio_flush(&ioc) < 0) {
        printf("netget: https: handshake or write failed (engine error %d)\n", br_ssl_engine_last_error(&sc.eng));
        k1kc_net_close();
        return 0;
    }
    size_t n = 0;
    for (;;) {
        int r = br_sslio_read(&ioc, body + n, sizeof body - 1 - n);
        if (r <= 0) break;
        n += (size_t)r;
    }
    br_ssl_session_parameters sp;
    br_ssl_engine_get_session_parameters(&sc.eng, &sp);
    printf("netget: https: TLS version %#x, cipher suite %#x\n", (unsigned)sp.version, (unsigned)sp.cipher_suite);
    br_sslio_close(&ioc);
    k1kc_net_close();
    return check("https", n);
}

/* ---- the libcurl subset ---- */

struct sink {
    char data[1024];
    size_t len;
    int calls;
};

static size_t collect(char *p, size_t size, size_t n, void *user) {
    struct sink *s = user;
    size_t bytes = size * n;
    if (s->len + bytes < sizeof s->data) {
        memcpy(s->data + s->len, p, bytes);
        s->len += bytes;
        s->data[s->len] = 0;
    }
    return bytes;
}

static int progress(void *user, curl_off_t dt, curl_off_t dn, curl_off_t ut, curl_off_t un) {
    (void)dt; (void)ut; (void)un;
    ((struct sink *)user)->calls += dn > 0;
    return 0;
}

static int fetch(const char *url, struct sink *s, int follow, int fail, int head, long *code) {
    memset(s, 0, sizeof *s);
    CURL *h = curl_easy_init();
    curl_easy_setopt(h, CURLOPT_URL, url);
    curl_easy_setopt(h, CURLOPT_USERAGENT, "netget/1");
    curl_easy_setopt(h, CURLOPT_WRITEFUNCTION, collect);
    curl_easy_setopt(h, CURLOPT_WRITEDATA, s);
    curl_easy_setopt(h, CURLOPT_NOPROGRESS, 0L);
    curl_easy_setopt(h, CURLOPT_XFERINFOFUNCTION, progress);
    curl_easy_setopt(h, CURLOPT_XFERINFODATA, s);
    curl_easy_setopt(h, CURLOPT_FOLLOWLOCATION, (long)follow);
    curl_easy_setopt(h, CURLOPT_FAILONERROR, (long)fail);
    curl_easy_setopt(h, CURLOPT_NOBODY, (long)head);
    curl_easy_setopt(h, CURLOPT_TIMEOUT, 20L);
    int rc = curl_easy_perform(h);
    curl_easy_getinfo(h, CURLINFO_RESPONSE_CODE, code);
    curl_easy_cleanup(h);
    return rc;
}

static int curl_tests(void) {
    struct sink s;
    long code = 0;
    int ok = 1;
#define EXPECT(cond, what) do { if (!(cond)) { printf("netget: curl: FAILED %s\n", what); ok = 0; } } while (0)

    int rc = fetch("http://10.0.2.2:18791/k1k-net.txt", &s, 0, 0, 0, &code);
    EXPECT(rc == 0 && code == 200 && strstr(s.data, "K1K-NET-OK") && s.calls > 0, "http get with progress");
    rc = fetch("https://10.0.2.2:18792/k1k-net.txt", &s, 0, 0, 0, &code);
    EXPECT(rc == 0 && code == 200 && strstr(s.data, "K1K-NET-OK"), "https get");
    rc = fetch("http://10.0.2.2:18791/k1k-net.txt", &s, 0, 0, 1, &code);
    EXPECT(rc == 0 && code == 200 && s.len == 0, "head request");
    rc = fetch("http://10.0.2.2:18791/missing", &s, 0, 1, 0, &code);
    EXPECT(rc == CURLE_HTTP_RETURNED_ERROR && code == 404, "404 with failonerror");
    rc = fetch("http://10.0.2.2:18791/sub", &s, 1, 1, 0, &code);
    EXPECT(rc == 0 && code == 200 && strstr(s.data, "K1K-REDIR-OK"), "redirect followed");
    rc = fetch("ftp://10.0.2.2/x", &s, 0, 0, 0, &code);
    EXPECT(rc == CURLE_UNSUPPORTED_PROTOCOL, "unsupported scheme");
    printf("netget: curl: %s\n", ok ? "ok" : "failed");
    return ok;
}

static const char FIXTURE_CA_PEM[] =
    "-----BEGIN CERTIFICATE-----\n"
    "MIIBfDCCASOgAwIBAgIUIp6uqsQtLYoCkuW/i2d3jH7h0N8wCgYIKoZIzj0EAwIw\n"
    "EzERMA8GA1UEAwwIazFrLXRlc3QwIBcNMjYxMDI4MDI1OTEwWhgPMjEyNjEwMDQw\n"
    "MjU5MTBaMBMxETAPBgNVBAMMCGsxay10ZXN0MFkwEwYHKoZIzj0CAQYIKoZIzj0D\n"
    "AQcDQgAEO/EN+h4TpBFJIzfwOW3CrCuTaKGF+1WxZlQj9vvzPSyfc6nGYOljULFE\n"
    "AbiUzr4mOkTweT4/NBGT1dAJq+HdnKNTMFEwHQYDVR0OBBYEFKwPaVAodj3KkxMN\n"
    "/ppn4UwEypfYMB8GA1UdIwQYMBaAFKwPaVAodj3KkxMN/ppn4UwEypfYMA8GA1Ud\n"
    "EwEB/wQFMAMBAf8wCgYIKoZIzj0EAwIDRwAwRAIgKMqMV4jaXYdyB4Jz3LrmxJHC\n"
    "SIjx/InhrgJj11usAlUCIEWEd7KpK+1h0TUtUKkOpGGl9JH8XY3nNyMvoNPGjRyl\n"
    "-----END CERTIFICATE-----\n"
    ;
static const char UNTRUSTED_CA_PEM[] =
    "-----BEGIN CERTIFICATE-----\n"
    "MIIBZTCCAQqgAwIBAgIUQfKc6JUlBDPxZrZwfEEVTVdujQowCgYIKoZIzj0EAwIw\n"
    "GDEWMBQGA1UEAwwNazFrLXVudHJ1c3RlZDAeFw0yNjEyMjcyMTE0MTZaFw0zNjEy\n"
    "MjQyMTE0MTZaMBgxFjAUBgNVBAMMDWsxay11bnRydXN0ZWQwWTATBgcqhkjOPQIB\n"
    "BggqhkjOPQMBBwNCAASuMNcySC6AIwEXOoTDtneTSlVoT1RhF/baAXf/L6VAzLT7\n"
    "Uo+sb8bwxef6zctc/WYoLkg3riygJWuAZepROyWYozIwMDAdBgNVHQ4EFgQUdzSg\n"
    "zIM0/AbX2DDCo4d88fgwYrkwDwYDVR0TAQH/BAUwAwEB/zAKBggqhkjOPQQDAgNJ\n"
    "ADBGAiEAueWN0SLApOeKR1yywvUfRHuiwHegXtv7LjxGWazlwwACIQCxNfpqzHnk\n"
    "rk6soadgqRzEaUQDB0xvTDvYFWXh2wYzEg==\n"
    "-----END CERTIFICATE-----\n"
    ;
/* ---- HTTP/1.1 chunked bodies and X.509 chain validation ---- */

static int chunked_test(void) {
    struct sink s;
    long code = 0;
    int rc = fetch("http://10.0.2.2:18791/chunked", &s, 0, 0, 0, &code);
    int ok = rc == CURLE_OK && code == 200 && s.len == 15 && memcmp(s.data, "K1K-CHUNKED-OK\n", 15) == 0;
    printf("netget: http11/chunked: %s\n", ok ? "ok" : "FAILED");
    return ok;
}

static int fetch_ca(const char *url, struct curl_blob *blob, struct sink *s, long *code) {
    memset(s, 0, sizeof *s);
    CURL *h = curl_easy_init();
    curl_easy_setopt(h, CURLOPT_URL, url);
    curl_easy_setopt(h, CURLOPT_USERAGENT, "netget/1");
    curl_easy_setopt(h, CURLOPT_WRITEFUNCTION, collect);
    curl_easy_setopt(h, CURLOPT_WRITEDATA, s);
    curl_easy_setopt(h, CURLOPT_TIMEOUT, 20L);
    curl_easy_setopt(h, CURLOPT_CAINFO_BLOB, blob);
    int rc = curl_easy_perform(h);
    curl_easy_getinfo(h, CURLINFO_RESPONSE_CODE, code);
    curl_easy_cleanup(h);
    return rc;
}

static int ca_tests(void) {
    struct sink s;
    long code = 0;
    struct curl_blob good = { (void *)FIXTURE_CA_PEM, sizeof FIXTURE_CA_PEM - 1, CURL_BLOB_COPY };
    int rc = fetch_ca("https://10.0.2.2:18792/k1k-net.txt", &good, &s, &code);
    int ok = rc == CURLE_OK && code == 200 && strstr(s.data, "K1K-NET-OK") != NULL;
    printf("netget: tls/x509-ca: %s\n", ok ? "ok" : "FAILED");
    struct curl_blob untrusted = { (void *)UNTRUSTED_CA_PEM, sizeof UNTRUSTED_CA_PEM - 1, CURL_BLOB_COPY };
    long code2 = 0;
    int rc2 = fetch_ca("https://10.0.2.2:18792/k1k-net.txt", &untrusted, &s, &code2);
    int refused = rc2 == CURLE_PEER_FAILED_VERIFICATION;
    printf("netget: tls/untrusted-ca: %s\n", refused ? "refused" : "FAILED (accepted)");
    return ok && refused;
}

/* The same fetch through the POSIX socket API: socket/connect/send/recv/close
   on descriptors >= SOCK_FD_BASE. */
static int posix_socket_test(void) {
    int fd = socket(AF_INET, SOCK_STREAM, 0);
    if (fd < 0) {
        printf("netget: posix-socket: socket failed (errno %d)\n", errno);
        return 0;
    }
    struct sockaddr_in sa;
    memset(&sa, 0, sizeof sa);
    sa.sin_family = AF_INET;
    sa.sin_port = htons(18791);
    if (inet_pton(AF_INET, "10.0.2.2", &sa.sin_addr) != 1) {
        printf("netget: posix-socket: inet_pton failed\n");
        close(fd);
        return 0;
    }
    if (connect(fd, (struct sockaddr *)&sa, sizeof sa) != 0) {
        printf("netget: posix-socket: connect failed (errno %d)\n", errno);
        close(fd);
        return 0;
    }
    const char *req = "GET /k1k-net.txt HTTP/1.0\r\nHost: 10.0.2.2\r\n\r\n";
    if (send(fd, req, strlen(req), 0) < 0) {
        printf("netget: posix-socket: send failed (errno %d)\n", errno);
        close(fd);
        return 0;
    }
    size_t n = 0;
    while (n < sizeof body - 1) {
        k1k_ssize_t r = recv(fd, body + n, sizeof body - 1 - n, 0);
        if (r <= 0) break;
        n += (size_t)r;
    }
    close(fd);
    body[n] = 0;
    int ok = strstr((char *)body, "K1K-NET-OK") != NULL;
    printf("netget: posix-socket: %s (%u bytes)\n", ok ? "ok" : "FAILED", (unsigned)n);
    return ok;
}

int main(void) {
    int a = plain();

    if (a) printf("netget: http ok\n");
    int b = secure();
    if (b) printf("netget: https ok\n");
    int c = curl_tests();
    int d = chunked_test();
    int e = ca_tests();
    int f = posix_socket_test();
    return a && b && c && d && e && f ? 0 : 1;
}

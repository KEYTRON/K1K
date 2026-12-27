/* Host unit test for the pure socket helpers of libc/src/socket.c: byte order
 * and dotted quads. Nothing here calls into K1K.
 *
 *   cc -O1 -Wall -Wextra -idirafter libc/include libc/tests/socket-mmap-test.c */
#define K1K_HOST_TEST 1
#include "../src/socket.c"

#include <stdio.h>
#include <string.h>

static int failures;

#define CHECK(cond) do { \
    if (!(cond)) { printf("FAIL %s:%d: %s\n", __FILE__, __LINE__, #cond); failures++; } \
} while (0)

static int is_bytes(const void *p, unsigned a, unsigned b, unsigned c, unsigned d) {
    const unsigned char *x = p;
    return x[0] == a && x[1] == b && x[2] == c && x[3] == d;
}

int main(void) {
    /* byte order */
    CHECK(htons(0x1234u) == 0x3412u);
    CHECK(ntohs(0x3412u) == 0x1234u);
    CHECK(htonl(0x0A000202u) == 0x0202000Au);
    CHECK(ntohl(0x0202000Au) == 0x0A000202u);
    CHECK(ntohs(htons(18791u)) == 18791u);
    CHECK(ntohl(htonl(0xDEADBEEFu)) == 0xDEADBEEFu);
    CHECK(htons(0) == 0 && htonl(0) == 0);

    /* inet_pton: valid */
    struct in_addr a;
    memset(&a, 0xff, sizeof a);
    CHECK(inet_pton(AF_INET, "10.0.2.2", &a) == 1);
    CHECK(is_bytes(&a, 10, 0, 2, 2));
    CHECK(inet_pton(AF_INET, "0.0.0.0", &a) == 1 && is_bytes(&a, 0, 0, 0, 0));
    CHECK(inet_pton(AF_INET, "255.255.255.255", &a) == 1 && is_bytes(&a, 255, 255, 255, 255));
    CHECK(inet_pton(AF_INET, "127.0.0.1", &a) == 1 && is_bytes(&a, 127, 0, 0, 1));

    /* inet_pton: bad text is 0, another family is -1 */
    CHECK(inet_pton(AF_INET, "10.0.2", &a) == 0);
    CHECK(inet_pton(AF_INET, "10.0.2.256", &a) == 0);
    CHECK(inet_pton(AF_INET, "10.0.2.2.1", &a) == 0);
    CHECK(inet_pton(AF_INET, "10.0.2.2 ", &a) == 0);
    CHECK(inet_pton(AF_INET, "10.0.2.-2", &a) == 0);
    CHECK(inet_pton(AF_INET, "abc", &a) == 0);
    CHECK(inet_pton(AF_INET, "", &a) == 0);
    CHECK(inet_pton(AF_INET, "10.0.2.2x", &a) == 0);
    CHECK(inet_pton(AF_INET, ".10.0.2", &a) == 0);
    CHECK(inet_pton(AF_INET, "1234.1.1.1", &a) == 0);
    CHECK(inet_pton(AF_UNSPEC, "10.0.2.2", &a) == -1);

    /* inet_ntop round trip, and a buffer that is too small */
    char text[32];
    CHECK(inet_pton(AF_INET, "192.168.7.9", &a) == 1);
    CHECK(inet_ntop(AF_INET, &a, text, sizeof text) == text);
    CHECK(strcmp(text, "192.168.7.9") == 0);
    CHECK(inet_pton(AF_INET, "10.0.2.2", &a) == 1);
    CHECK(inet_ntop(AF_INET, &a, text, sizeof text) != NULL && strcmp(text, "10.0.2.2") == 0);
    CHECK(inet_ntop(AF_INET, &a, text, 8) == NULL);
    CHECK(inet_ntop(AF_INET, &a, text, 9) != NULL && strcmp(text, "10.0.2.2") == 0);
    CHECK(inet_ntop(AF_UNSPEC, &a, text, sizeof text) == NULL);

    /* inet_addr: network order in memory, INADDR_NONE for garbage */
    uint32_t v = inet_addr("10.0.2.2");
    CHECK(is_bytes(&v, 10, 0, 2, 2));
    CHECK(inet_addr("not-an-address") == INADDR_NONE);
    CHECK(inet_addr("10.0.2.300") == INADDR_NONE);

    if (failures) {
        printf("socket-mmap-test: %d failure(s)\n", failures);
        return 1;
    }
    printf("socket-mmap-test: ok\n");
    return 0;
}

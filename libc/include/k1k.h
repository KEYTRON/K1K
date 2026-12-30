/* The few calls that reach K1K itself; everything else in this library is plain C
   on top of them. Implemented in user/libc-sys (Rust). */
#ifndef K1K_H
#define K1K_H
#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

_Noreturn void k1kc_exit(int code);
long k1kc_write(int fd, const void *buf, size_t len);
int k1kc_getkey(void);
uint64_t k1kc_uptime_ms(void);
uint64_t k1kc_uptime_ns(void);
/* stat through the file service, on whichever volume the path routes to:
   0 on success, -1 without the capability, -2 unreachable, -3 no such file. */
int k1kc_stat(const char *path, size_t path_len, uint64_t *out_size, int *out_is_dir);
int64_t k1kc_time(void);
uint32_t k1kc_task_id(void);
/* This task's id, as getpid() reports it; always positive. */
int k1kc_getpid(void);
void *k1kc_alloc(size_t size);
void k1kc_free(void *ptr, size_t size);
int k1kc_load(const char *path, size_t path_len, unsigned char **out, size_t *out_len);
void k1kc_unload(unsigned char *ptr, size_t len);

/* The writable file API; needs the fs capability (FAT16 volume). With an
   optional k1fs capability a second, native volume appears at /k1fs: paths
   that are "/k1fs" or start with "/k1fs/" are routed to it with the prefix
   stripped, so one call site reaches both volumes. All five share one
   contract: 0 on success; on refusal the fsproto status (1 no such file, 2 is
   a directory, 3 not a directory, 6 invalid name, 7 no space left,
   10 the name already exists, 11 directory not empty, ...); -1 without the
   capability for that volume, -2 when the service cannot be reached.
   rename is atomic and may cross directories within one volume, replacing an
   existing destination; across the two volumes it is -3 (EXDEV). */
int k1kc_mkdir(const char *path, size_t path_len);
int k1kc_create(const char *path, size_t path_len, const void *data, size_t data_len, int replace);
int k1kc_unlink(const char *path, size_t path_len);
int k1kc_rename(const char *old_path, size_t old_len, const char *new_path, size_t new_len);
int k1kc_rmdir(const char *path, size_t path_len);

/* TCP through the `net` service (needs the `net` capability in the manifest).
   connect: 0, or a positive net status (2 timeout, 3 refused), negative without
   the capability. recv: count, 0 = the peer closed, -1 error, -2 timeout. */
int k1kc_net_connect(uint32_t ip_be, uint16_t port);
long k1kc_net_send(const void *data, size_t len);
long k1kc_net_recv(void *out, size_t max);
void k1kc_net_close(void);
/* name -> IPv4 address (big-endian in *ip_be); 0 or -1. */
int k1kc_net_resolve(const char *name, size_t len, uint32_t *ip_be);
/* Kernel entropy (RDRAND when available); the timing fallback is not secure. */
void k1kc_entropy(void *out, size_t len);

/* Page-backed anonymous memory: `pages` 4 KiB pages as one kernel memory
   object, mapped read-write; NULL when the kernel or the table refuses.
   k1kc_munmap_pages gives the mapping back (0, or -1 for a foreign pointer). */
void *k1kc_mmap_pages(size_t pages);
int k1kc_munmap_pages(void *ptr, size_t pages);

/* Sockets over netproto; handles are the ids the `net` service hands out.
   ip_be is the address as one big-endian u32 (10.0.2.2 is 0x0A000202) and
   ports are host order. tcp_connect returns the client's default socket.
   send/recv: bytes, or -1 on error and -2 on timeout / nothing ready. */
int k1kc_sock_tcp_connect(uint32_t ip_be, uint16_t port);
int k1kc_sock_tcp_listen(uint16_t port);
int k1kc_sock_tcp_accept(int handle, uint32_t *out_ip_be, uint16_t *out_port);
long k1kc_sock_tcp_send(int handle, const void *buf, size_t len);
long k1kc_sock_tcp_recv(int handle, void *buf, size_t len);
int k1kc_sock_tcp_close(int handle);
int k1kc_sock_udp_bind(uint16_t port);
long k1kc_sock_udp_sendto(int handle, uint32_t ip_be, uint16_t port, const void *buf, size_t len);
long k1kc_sock_udp_recvfrom(int handle, void *buf, size_t len, uint32_t *out_ip_be, uint16_t *out_port);
int k1kc_sock_udp_close(int handle);

#ifdef __cplusplus
}
#endif
#endif

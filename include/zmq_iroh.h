/* SPDX-License-Identifier: MPL-2.0 */
#ifndef ZMQ_IROH_H
#define ZMQ_IROH_H

#include <stddef.h>
#ifndef __cplusplus
#include <stdbool.h>
#endif

#define ZMQ_IROH_VERSION_MAJOR 0
#define ZMQ_IROH_VERSION_MINOR 2
#define ZMQ_IROH_VERSION_PATCH 0

#if defined(_WIN32)
#if defined(_WIN64)
typedef unsigned __int64 zmi_fd_t;
#else
typedef unsigned int zmi_fd_t;
#endif
#else
typedef int zmi_fd_t;
#endif

#ifdef __cplusplus
extern "C" {
#endif

struct zmi_config
{
    unsigned char secret[32];
    int discovery;
    int mode;
    int handover;
    int timeout;
    int window;
    const char *url;
    const char *addr;
    const char *relay;
};

int zmi_new (void **out);
void zmi_free (void *registry);

#if defined(__ANDROID__)
int zmi_init_android (void *vm, void *app);
#endif

int zmi_open (void *registry,
              const struct zmi_config *config,
              const unsigned char *peer_key,
              const char *service,
              void **port_out,
              zmi_fd_t *fd_out);
void zmi_stop (void *port);
void zmi_drop (void *port);
int zmi_dial (void *port);
int zmi_take (void *port,
              unsigned char *peer_out,
              void **control_out,
              zmi_fd_t *fd_out);
int zmi_bound_port (void *port);

void zmi_admitted (void *control);
void zmi_linger (void *control, int millis);
#if defined(_WIN32)
void zmi_retire (void *control, zmi_fd_t fd);
#endif
void zmi_release (void *control);

void zmi_public (const unsigned char *seed, unsigned char *key_out);
bool zmi_valid_key (const unsigned char *key);
int zmi_valid_text (const char *text, int kind);
int zmi_url (const char *text, char *out, size_t capacity);
bool zmi_tracing (bool enable);

#ifdef __cplusplus
}
#endif

#endif

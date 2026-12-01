#include <errno.h>
#include <infiniband/verbs.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

struct mrv300_dm_handle {
    struct ibv_context *ctx;
    struct ibv_dm *dm;
    void *va;
    size_t len;
};

static void *find_new_uverbs_mmap(size_t len, void *exclude_va) {
    FILE *f = fopen("/proc/self/maps", "r");
    if (!f)
        return NULL;
    char line[512];
    void *found = NULL;
    while (fgets(line, sizeof(line), f)) {
        if (strstr(line, "/dev/infiniband/uverbs") && strstr(line, "rw-s")) {
            unsigned long s = 0, e = 0;
            if (sscanf(line, "%lx-%lx", &s, &e) == 2 && (e - s) == len) {
                if ((void *)s != exclude_va) {
                    found = (void *)s;
                    break;
                }
            }
        }
    }
    fclose(f);
    return found;
}

struct mrv300_dm_handle *mrv300_dm_open(const char *dev_name, size_t req_len, void *exclude_va) {
    int num = 0;
    struct ibv_device **list = ibv_get_device_list(&num);
    if (!list)
        return NULL;

    struct ibv_context *ctx = NULL;
    for (int i = 0; i < num; i++) {
        if (strcmp(ibv_get_device_name(list[i]), dev_name) == 0) {
            ctx = ibv_open_device(list[i]);
            break;
        }
    }
    ibv_free_device_list(list);
    if (!ctx)
        return NULL;

    struct ibv_device_attr_ex attr;
    memset(&attr, 0, sizeof(attr));
    if (ibv_query_device_ex(ctx, NULL, &attr) != 0 || attr.max_dm_size == 0) {
        ibv_close_device(ctx);
        return NULL;
    }

    size_t len = req_len ? req_len : (size_t)attr.max_dm_size;
    if (len > (size_t)attr.max_dm_size)
        len = (size_t)attr.max_dm_size;

    struct ibv_alloc_dm_attr dm_attr = {
        .length = len,
        .log_align_req = 6,
        .comp_mask = 0,
    };
    struct ibv_dm *dm = ibv_alloc_dm(ctx, &dm_attr);
    if (!dm) {
        ibv_close_device(ctx);
        return NULL;
    }

    void *va = find_new_uverbs_mmap(len, exclude_va);
    if (!va) {
        ibv_free_dm(dm);
        ibv_close_device(ctx);
        return NULL;
    }

    struct mrv300_dm_handle *h = calloc(1, sizeof(*h));
    if (!h) {
        ibv_free_dm(dm);
        ibv_close_device(ctx);
        return NULL;
    }
    h->ctx = ctx;
    h->dm = dm;
    h->va = va;
    h->len = len;
    return h;
}

void *mrv300_dm_va(const struct mrv300_dm_handle *h) {
    return h ? h->va : NULL;
}

size_t mrv300_dm_len(const struct mrv300_dm_handle *h) {
    return h ? h->len : 0;
}

int mrv300_dm_write(struct mrv300_dm_handle *h, uint64_t off, const void *src, size_t len) {
    return ibv_memcpy_to_dm(h->dm, off, src, len);
}

int mrv300_dm_read(struct mrv300_dm_handle *h, uint64_t off, void *dst, size_t len) {
    return ibv_memcpy_from_dm(dst, h->dm, off, len);
}

void mrv300_dm_close(struct mrv300_dm_handle *h) {
    if (!h)
        return;
    if (h->dm)
        ibv_free_dm(h->dm);
    if (h->ctx)
        ibv_close_device(h->ctx);
    free(h);
}

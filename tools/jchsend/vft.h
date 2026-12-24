#ifndef JCHSEND_VFT_H
#define JCHSEND_VFT_H

#include <stddef.h>
#include <stdint.h>

enum {
    VFT_LIMIT = 100000000,
    VFT_BASENAME = 255,
    VFT_ACTIVE = 193,
    VFT_QUIET = 4,
    VFT_SIDE = VFT_ACTIVE + 2 * VFT_QUIET,
    VFT_PAYLOAD = 8032,
    VFT_DIGEST = 32,
};

struct vft_sender {
    const uint8_t *file;
    unsigned size;
    const char *basename;
    unsigned basename_size;
    uint8_t digest[VFT_DIGEST];
    uint8_t powers[512], logs[256], generator[17];
};

void vft_prepare(struct vft_sender *sender, const uint8_t *file, unsigned size,
                 const char *basename, unsigned basename_size);
unsigned vft_frames(const struct vft_sender *sender);
/* 按行输出 201×201 个灰阶编号，0 为黑，3 为白。 */
void vft_frame(const struct vft_sender *sender, unsigned index,
               uint8_t cells[VFT_SIDE * VFT_SIDE]);
void vft_sha256(const uint8_t *bytes, size_t len, uint8_t digest[VFT_DIGEST]);

#endif

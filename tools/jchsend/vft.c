#include "vft.h"

#include <string.h>

/* 系统码 RS(255,239)：35 组码字交织，使空间上相邻的错误分散到不同组。 */
enum { LANES = 35, DATA = 239, CODEWORD = 255, PARITY = CODEWORD - DATA,
       PACKET = LANES * DATA, NAME_OFFSET = 46, PAYLOAD_OFFSET = 301,
       HASH_OFFSET = PAYLOAD_OFFSET + VFT_PAYLOAD, FINDER = 17,
       CORNER = VFT_ACTIVE - FINDER, SWATCH_START = 20, SWATCH_END = 32 };

_Static_assert(NAME_OFFSET + VFT_BASENAME == PAYLOAD_OFFSET, "文件名区域尺寸错误");
_Static_assert(HASH_OFFSET + VFT_DIGEST == PACKET, "数据包尺寸错误");
_Static_assert(VFT_ACTIVE * VFT_ACTIVE - 4 * FINDER * FINDER - 3 * 12 >=
               LANES * CODEWORD * 4, "编码矩阵容量不足");

static uint8_t multiply(const struct vft_sender *sender, uint8_t a, uint8_t b)
{
    return a && b ? sender->powers[sender->logs[a] + sender->logs[b]] : 0;
}

void vft_prepare(struct vft_sender *sender, const uint8_t *file, unsigned size,
                 const char *basename, unsigned basename_size)
{
    sender->file = file;
    sender->size = size;
    sender->basename = basename;
    sender->basename_size = basename_size;
    vft_sha256(file, size, sender->digest);

    unsigned value = 1;
    for (int i = 0; i < CODEWORD; ++i) {
        sender->powers[i] = (uint8_t)value;
        sender->logs[value] = (uint8_t)i;
        value <<= 1;
        if (value & 256)
            value ^= 0x11d;
    }
    for (int i = CODEWORD; i < (int)sizeof(sender->powers); ++i)
        sender->powers[i] = sender->powers[i - CODEWORD];

    /* 从最高次项开始存储 ∏(x + 2^i), i = 0..15。 */
    memset(sender->generator, 0, sizeof(sender->generator));
    sender->generator[0] = 1;
    for (int i = 0; i < PARITY; ++i)
        for (int j = i + 1; j >= 1; --j)
            sender->generator[j] ^= multiply(sender, sender->generator[j - 1], sender->powers[i]);
}

unsigned vft_frames(const struct vft_sender *sender)
{
    return sender->size == 0 ? 1 : (sender->size + VFT_PAYLOAD - 1) / VFT_PAYLOAD;
}

static void put32(uint8_t *bytes, uint32_t value)
{
    for (int i = 0; i < 4; ++i)
        bytes[i] = (uint8_t)(value >> (8 * i));
}

static void encode(const struct vft_sender *sender, unsigned index, uint8_t *stream)
{
    uint8_t packet[PACKET] = { 'V', 'F', 'T', '1' };
    put32(packet + 4, sender->size);
    put32(packet + 8, index);
    memcpy(packet + 12, sender->digest, VFT_DIGEST);
    packet[44] = (uint8_t)sender->basename_size;
    packet[45] = (uint8_t)(sender->basename_size >> 8);
    memcpy(packet + NAME_OFFSET, sender->basename, sender->basename_size);
    const unsigned offset = index * VFT_PAYLOAD;
    const unsigned remaining = sender->size - offset;
    memcpy(packet + PAYLOAD_OFFSET, sender->file + offset,
           remaining < VFT_PAYLOAD ? remaining : VFT_PAYLOAD);
    vft_sha256(packet, HASH_OFFSET, packet + HASH_OFFSET);

    for (int lane = 0; lane < LANES; ++lane) {
        uint8_t remainder[CODEWORD] = {0};
        const uint8_t *word = packet + lane * DATA;
        memcpy(remainder, word, DATA);
        for (int column = 0; column < DATA; ++column) {
            uint8_t lead = remainder[column];
            if (lead)
                for (int coefficient = 1; coefficient <= PARITY; ++coefficient)
                    remainder[column + coefficient] ^=
                        multiply(sender, lead, sender->generator[coefficient]);
            stream[column * LANES + lane] = word[column];
        }
        for (int column = DATA; column < CODEWORD; ++column)
            stream[column * LANES + lane] = remainder[column];
    }
}

static int from_center(int coord)
{
    if (coord >= CORNER)
        coord -= CORNER;
    return coord < 8 ? 8 - coord : coord - 8;
}

void vft_frame(const struct vft_sender *sender, unsigned index,
               uint8_t cells[VFT_SIDE * VFT_SIDE])
{
    uint8_t stream[LANES * CODEWORD];
    encode(sender, index, stream);
    memset(cells, 3, VFT_SIDE * VFT_SIDE);

    unsigned symbol = 0;
    for (int y = 0; y < VFT_ACTIVE; ++y) {
        uint8_t *row = cells + (y + VFT_QUIET) * VFT_SIDE + VFT_QUIET;
        for (int x = 0; x < VFT_ACTIVE; ++x) {
            if ((y < FINDER || y >= CORNER) && (x < FINDER || x >= CORNER)) {
                int dx = from_center(x), dy = from_center(y);
                int radius = dx > dy ? dx : dy;
                row[x] = radius <= 2 || (radius >= 5 && radius <= 7) ? 0 : 3;
            } else if (y < 3 && x >= SWATCH_START && x < SWATCH_END) {
                row[x] = (uint8_t)((x - SWATCH_START) / 3);
            } else if (symbol < sizeof(stream) * 4) {
                row[x] = (uint8_t)((stream[symbol / 4] >> (6 - 2 * (symbol % 4))) & 3);
                ++symbol;
            }
        }
    }
}

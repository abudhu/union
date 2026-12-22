// Real Metal, synthetic NV12, shared offscreen target. No layer, window or decoder.
typedef struct { uint8_t b, g, r, a; } SharpPixel;

static BOOL sharp_color(SharpPixel p, int r, int g, int b, int tolerance) {
    return p.a == 255 && abs(p.r - r) <= tolerance && abs(p.g - g) <= tolerance && abs(p.b - b) <= tolerance;
}

static BOOL sharp_read(UnionSharpPass *pass, id<MTLDevice> device, CVPixelBufferRef image,
                       NSUInteger width, NSUInteger height, void *pixels) {
    MTLTextureDescriptor *desc = [MTLTextureDescriptor texture2DDescriptorWithPixelFormat:MTLPixelFormatBGRA8Unorm
        width:width height:height mipmapped:NO];
    desc.storageMode = MTLStorageModeShared;
    desc.usage = MTLTextureUsageRenderTarget;
    id<MTLTexture> target = [device newTextureWithDescriptor:desc];
    if (!target || [pass draw:image into:target] != 0) {
        check(NO, "Metal renders the synthetic 420v frame to completion");
        return NO;
    }
    [target getBytes:pixels bytesPerRow:width * sizeof(SharpPixel)
          fromRegion:MTLRegionMake2D(0, 0, width, height) mipmapLevel:0];
    return YES;
}

// 64x48 clean aperture in the padded fixture below. At 4:3 reduction these
// stems land +/-1/6 and +/-1/2 source pixels from the nearest output center.
// Both grays leave headroom so clipping to black/white cannot hide ringing.
static void sharp_fractional_stems(UnionSharpPass *pass, id<MTLDevice> device,
                                   CVPixelBufferRef image, int left, int top) {
    if (CVPixelBufferLockBaseAddress(image, 0)) { check(NO, "writable stem fixture"); return; }
    uint8_t *luma = CVPixelBufferGetBaseAddressOfPlane(image, 0);
    uint8_t *uv = CVPixelBufferGetBaseAddressOfPlane(image, 1);
    size_t pitch = CVPixelBufferGetBytesPerRowOfPlane(image, 0);
    size_t uvPitch = CVPixelBufferGetBytesPerRowOfPlane(image, 1);
    for (int y = 0; y < 48; ++y) {
        for (int x = 0; x < 64; ++x) {
            BOOL vertical = x < 40;
            int pos = vertical ? x : y;
            BOOL stem = pos == 8 || pos == 17 || pos == 26 || pos == 35;
            BOOL dark = vertical ? stem : !stem;
            uint8_t value = dark ? 46 : 206;
            // A weaker step below the vertical stems needs a tighter bound.
            if (vertical && y >= 40) value = x < 18 ? 150 : 126;
            luma[(top + y) * pitch + left + x] = value;
        }
        if (!(y & 1)) memset(uv + (top + y) / 2 * uvPitch + left, 128, 64);
    }
    if (CVPixelBufferUnlockBaseAddress(image, 0)) { check(NO, "publish stem fixture"); return; }
    SharpPixel pixels[36][48];
    if (!sharp_read(pass, device, image, 48, 36, pixels)) return;
    // Limited-range 46 and 206 map to 35 and 221. Measure contrast against
    // those plateaus, never an adjacent halo that would reward overshoot.
    int near = 255, half = 255, halo = 0;
    const int centers[] = {6, 13, 19, 26};
    for (int i = 0; i < 4; ++i) {
        int c = centers[i];
        int contrast = MIN(221 - pixels[4][c].r, pixels[c][42].r - 35);
        if (i == 0 || i == 3) near = MIN(near, contrast);
        else half = MIN(half, contrast);
    }
    for (int y = 0; y < 36; ++y) {
        for (int x = 0; x < 48; ++x) {
            int value = pixels[y][x].r;
            halo = MAX(halo, MAX(35 - value, value - 221));
        }
    }
    printf("Metal 4:3 stem contrast (1/6, 1/2): %d, %d of 186; peak halo: %d/255\n", near, half, halo);
    check(near >= 148 && half >= 109, "fractional dark and light stems retain contrast across both axes");
    check(halo <= 4, "bounded overshoot on both sides of stems and the background step");
    check(sharp_color(pixels[33][12], 156, 156, 156, 2) && sharp_color(pixels[33][14], 128, 128, 128, 2),
          "low-contrast edge stays within two levels of its own plateaus");
}

static void test_sharp_pass(void) {
    id<MTLDevice> device = MTLCreateSystemDefaultDevice();
    UnionSharpPass *pass = device ? [[UnionSharpPass alloc] initWithDevice:device] : nil;
    if (!pass) { check(NO, "Metal device and runtime-compiled Sharper Fit pipeline"); return; }
    NSDictionary *attrs = @{(__bridge NSString *)kCVPixelBufferMetalCompatibilityKey:@YES,
                            (__bridge NSString *)kCVPixelBufferIOSurfacePropertiesKey:@{}};
    CVPixelBufferRef image = NULL;
    if (CVPixelBufferCreate(NULL, 80, 64, kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
                            (__bridge CFDictionaryRef)attrs, &image)) {
        check(NO, "IOSurface-backed NV12 fixture"); return;
    }
    @try {
        NSDictionary *crop = @{(__bridge NSString *)kCVImageBufferCleanApertureWidthKey:@64,
                               (__bridge NSString *)kCVImageBufferCleanApertureHeightKey:@48,
                               (__bridge NSString *)kCVImageBufferCleanApertureHorizontalOffsetKey:@(-4),
                               (__bridge NSString *)kCVImageBufferCleanApertureVerticalOffsetKey:@4};
        CVBufferSetAttachment(image, kCVImageBufferCleanApertureKey, (__bridge CFDictionaryRef)crop,
                              kCVAttachmentMode_ShouldPropagate);
        CGRect clean = CVImageBufferGetCleanRect(image);
        int left = clean.origin.x, top = 64 - CGRectGetMaxY(clean);
        if (left != 4 || (top != 4 && top != 12) || CVPixelBufferLockBaseAddress(image, 0)) {
            check(NO, "asymmetrically padded, writable fixture"); return;
        }
        uint8_t *luma = CVPixelBufferGetBaseAddressOfPlane(image, 0);
        uint8_t *uv = CVPixelBufferGetBaseAddressOfPlane(image, 1);
        size_t pitch = CVPixelBufferGetBytesPerRowOfPlane(image, 0);
        size_t uvPitch = CVPixelBufferGetBytesPerRowOfPlane(image, 1);
        // Poison both planes outside the clean rectangle. Primary vectors match
        // the host converter; the middle band has a one-pixel dark text stem.
        for (int y = 0; y < 64; ++y) memset(luma + y * pitch, 235, 80);
        for (int y = 0; y < 32; ++y) memset(uv + y * uvPitch, 240, 80);
        const uint8_t bars[][3] = {{63,102,240}, {173,42,26}, {32,240,118}, {235,128,128}};
        for (int y = 0; y < 48; ++y) {
            for (int x = 0; x < 64; ++x) {
                const uint8_t *bar = bars[x / 16];
                uint8_t value;
                if (y < 12) value = bar[0];
                else if (y < 24) value = x == 16 ? 91 : 160;
                else if (y < 40) value = ((x < 32 ? x : y) & 1) ? 235 : 16;
                else value = x < 32 ? 16 : 126;
                luma[(top + y) * pitch + left + x] = value;
                if (!(y & 1) && !(x & 1)) {
                    uint8_t *pair = uv + (top + y) / 2 * uvPitch + left + x;
                    pair[0] = y < 12 ? bar[1] : 128;
                    pair[1] = y < 12 ? bar[2] : 128;
                }
            }
        }
        if (CVPixelBufferUnlockBaseAddress(image, 0)) { check(NO, "publish NV12 fixture"); return; }
        SharpPixel native[48][64];
        if (!sharp_read(pass, device, image, 64, 48, native)) return;
        check(sharp_color(native[4][8], 255, 0, 0, 2) && sharp_color(native[4][24], 0, 255, 0, 2) &&
              sharp_color(native[4][40], 0, 0, 255, 2) && sharp_color(native[4][56], 255, 255, 255, 1) &&
              sharp_color(native[44][8], 0, 0, 0, 1), "limited BT.709 primaries, range, BGRA and top-left orientation");
        // Unfiltered Y=91 and 160 map to 87 and 168. Both sides should gain a
        // little contrast without crushing the stem or leaving a bright trail.
        check(native[18][16].r >= 75 && native[18][16].r <= 85 &&
              native[18][15].r >= 169 && native[18][15].r <= 178 &&
              sharp_color(native[18][13], 168, 168, 168, 1), "bounded luma sharpening of a one-pixel stem");
        SharpPixel large[96][128];
        if (!sharp_read(pass, device, image, 128, 96, large)) return;
        check(sharp_color(large[0][0], 255, 0, 0, 2) && sharp_color(large[0][127], 255, 255, 255, 1) &&
              sharp_color(large[95][0], 0, 0, 0, 1) && sharp_color(large[95][127], 128, 128, 128, 1),
              "luma and chroma extend clean edges, not decoder padding");
        check(large[36][32].r < 101 && large[36][33].r < 101 && large[36][31].r > 150,
              "magnification preserves fine strokes beyond bilinear contrast");
        SharpPixel small[15][20];
        if (!sharp_read(pass, device, image, 20, 15, small)) return;
        BOOL smooth = YES;
        for (int y = 9; y <= 10; ++y) {
            for (int x = 2; x < 18; ++x) {
                if (x < 8 || x >= 12) smooth &= sharp_color(small[y][x], 128, 128, 128, 8);
            }
        }
        check(smooth, "nonintegral 3.2:1 reduction rejects horizontal and vertical one-pixel moire");
        SharpPixel medium[30][40];
        if (!sharp_read(pass, device, image, 40, 30, medium)) return;
        smooth = YES;
        for (int y = 17; y <= 22; ++y) {
            for (int x = 2; x < 38; ++x) {
                if (x < 18 || x >= 22) smooth &= sharp_color(medium[y][x], 128, 128, 128, 6);
            }
        }
        check(smooth, "8:5 reduction attenuates alternating stripes, not just isolated strokes");
        sharp_fractional_stems(pass, device, image, left, top);
    } @finally { CVPixelBufferRelease(image); }
}

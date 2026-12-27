// Native half of media.rs. libavfilter, the encoders and wgpu share one VkDevice.
#include <arpa/inet.h>
#include <errno.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>

#include <libavcodec/avcodec.h>
#include <libavfilter/buffersink.h>
#include <libavfilter/buffersrc.h>
#include <libavformat/avformat.h>
#include <libavutil/hwcontext_vulkan.h>
#include <libavutil/mem.h>
#include <libavutil/opt.h>
#include <srt/srt.h>

typedef struct {
    VkInstance instance;
    VkPhysicalDevice physical;
    VkDevice device;
    const char *const *extensions;
    uint32_t num_extensions, graphics, video, width, height, fps, bitrate, max_bitrate;
    bool nvenc, hevc;
} Config;

typedef struct {
    char *name;
    unsigned x, y;
    AVFilterGraph *graph;
    AVFilterContext *source, *sink;
    AVCodecContext *encoder;
    AVFormatContext *mux;
    SRTSOCKET client;
    bool waiting_for_key;
} Output;

typedef struct {
    Config config;
    VkPhysicalDeviceVulkan12Features v12;
    VkPhysicalDeviceVulkan13Features v13;
    VkPhysicalDeviceVideoMaintenance1FeaturesKHR maintenance;
    AVFrame *canvas, *cuda, *filtered;
    AVPacket *packet;
    Output **outputs;
    int count;
    bool srt_started;
    SRTSOCKET listener;
    int poll;
} Pipeline;

// Each object is attached to Pipeline as soon as allocated, including on failure.
#define TRY(expr) do { int ret_ = (expr); if (ret_ < 0) return ret_; } while (0)

static int allocate_frame(AVFrame **frame, AVBufferRef *device, enum AVPixelFormat format,
                          const Config *config) {
    *frame = av_frame_alloc();
    if (!*frame)
        return AVERROR(ENOMEM);
    AVBufferRef *pool = av_hwframe_ctx_alloc(device);
    if (!pool)
        return AVERROR(ENOMEM);
    AVHWFramesContext *frames = (AVHWFramesContext *)pool->data;
    frames->format = format;
    frames->sw_format = AV_PIX_FMT_RGBA;
    frames->width = config->width;
    frames->height = config->height;
    if (format == AV_PIX_FMT_VULKAN) {
        AVVulkanFramesContext *vk = frames->hwctx;
        vk->usage = VK_IMAGE_USAGE_COLOR_ATTACHMENT_BIT | VK_IMAGE_USAGE_SAMPLED_BIT |
                    VK_IMAGE_USAGE_STORAGE_BIT;
    }
    int ret = av_hwframe_ctx_init(pool);
    if (ret >= 0)
        ret = av_hwframe_get_buffer(pool, *frame, 0);
    av_buffer_unref(&pool);
    return ret;
}

static int open_frames(Pipeline *p, AVBufferRef *device) {
    Config *c = &p->config;
    AVVulkanDeviceContext *vk = ((AVHWDeviceContext *)device->data)->hwctx;
    vk->get_proc_addr = vkGetInstanceProcAddr;
    vk->inst = c->instance;
    vk->phys_dev = c->physical;
    vk->act_dev = c->device;
    vk->enabled_dev_extensions = c->extensions;
    vk->nb_enabled_dev_extensions = c->num_extensions;
    // create_device enables the supported core features on this same device.
    p->maintenance.sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_VIDEO_MAINTENANCE_1_FEATURES_KHR;
    p->v13.sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_VULKAN_1_3_FEATURES;
    p->v13.pNext = c->nvenc ? NULL : &p->maintenance;
    p->v12.sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_VULKAN_1_2_FEATURES;
    p->v12.pNext = &p->v13;
    vk->device_features.sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_FEATURES_2;
    vk->device_features.pNext = &p->v12;
    vkGetPhysicalDeviceFeatures2(c->physical, &vk->device_features);
    if (!p->v12.timelineSemaphore || !p->v13.synchronization2 ||
        (!c->nvenc && (!p->maintenance.videoMaintenance1 || !p->v12.runtimeDescriptorArray ||
                       !vk->device_features.features.shaderStorageImageWriteWithoutFormat)))
        return AVERROR(ENOTSUP);
    vk->qf[0] = (AVVulkanDeviceQueueFamily) {
        .idx = c->graphics, .num = 1,
        .flags = VK_QUEUE_GRAPHICS_BIT | VK_QUEUE_COMPUTE_BIT | VK_QUEUE_TRANSFER_BIT,
    };
    vk->nb_qf = 1;
    if (!c->nvenc) {
        if (c->video == c->graphics)
            vk->qf[0].flags |= VK_QUEUE_VIDEO_ENCODE_BIT_KHR;
        else
            vk->qf[vk->nb_qf++] = (AVVulkanDeviceQueueFamily) {
                .idx = c->video, .num = 1, .flags = VK_QUEUE_VIDEO_ENCODE_BIT_KHR,
            };
    }
    TRY(av_hwdevice_ctx_init(device));
    TRY(allocate_frame(&p->canvas, device, AV_PIX_FMT_VULKAN, c));
    if (c->nvenc) {
        // Derivation matches Vulkan and CUDA by GPU UUID, even on multi-GPU hosts.
        AVBufferRef *cuda = NULL;
        TRY(av_hwdevice_ctx_create_derived(&cuda, AV_HWDEVICE_TYPE_CUDA, device, 0));
        int ret = allocate_frame(&p->cuda, cuda, AV_PIX_FMT_CUDA, c);
        av_buffer_unref(&cuda);
        return ret;
    }
    return 0;
}

int bw_open(Pipeline **out, const Config *config, VkImage *image, VkSemaphore *sem) {
    Pipeline *p = *out = av_mallocz(sizeof(*p));
    if (!p)
        return AVERROR(ENOMEM);
    p->listener = SRT_INVALID_SOCK;
    p->poll = -1;
    p->config = *config;
    p->config.extensions = av_memdup(config->extensions,
                                     config->num_extensions * sizeof(*config->extensions));
    p->packet = av_packet_alloc();
    p->filtered = av_frame_alloc();
    if (!p->config.extensions || !p->packet || !p->filtered)
        return AVERROR(ENOMEM);
    AVBufferRef *device = av_hwdevice_ctx_alloc(AV_HWDEVICE_TYPE_VULKAN);
    if (!device)
        return AVERROR(ENOSYS);
    int ret = open_frames(p, device);
    av_buffer_unref(&device);
    if (ret < 0)
        return ret;
    AVVkFrame *frame = (AVVkFrame *)p->canvas->data[0];
    *image = frame->img[0];
    *sem = frame->sem[0];
    return 0;
}

uint64_t bw_timeline(Pipeline *p) {
    return ((AVVkFrame *)p->canvas->data[0])->sem_value[0];
}

static int open_filter(Pipeline *p, Output *o, unsigned w, unsigned h) {
    const Config *c = &p->config;
    const AVFilter *buffer = avfilter_get_by_name("buffer");
    const AVFilter *sink = avfilter_get_by_name("buffersink");
    const AVFilter *scale = avfilter_get_by_name(c->nvenc ? "scale_cuda" : "scale_vulkan");
    if (!buffer || !sink || !scale)
        return AVERROR_FILTER_NOT_FOUND;
    o->graph = avfilter_graph_alloc();
    if (!o->graph)
        return AVERROR(ENOMEM);
    o->graph->nb_threads = 1;
    o->source = avfilter_graph_alloc_filter(o->graph, buffer, "canvas");
    if (!o->source)
        return AVERROR(ENOMEM);
    const AVFrame *input = c->nvenc ? p->cuda : p->canvas;
    AVBufferSrcParameters *params = av_buffersrc_parameters_alloc();
    if (!params)
        return AVERROR(ENOMEM);
    params->format = input->format;
    params->width = input->width;
    params->height = input->height;
    params->time_base = (AVRational){1, c->fps};
    params->frame_rate = (AVRational){c->fps, 1};
    params->sample_aspect_ratio = (AVRational){1, 1};
    params->hw_frames_ctx = input->hw_frames_ctx;
    params->color_space = AVCOL_SPC_BT709;
    params->color_range = AVCOL_RANGE_JPEG;
    int ret = av_buffersrc_parameters_set(o->source, params);
    av_free(params);
    if (ret < 0)
        return ret;
    TRY(avfilter_init_str(o->source, NULL));
    char options[128];
    snprintf(options, sizeof(options), "w=%u:h=%u:format=nv12:out_range=limited%s",
             w, h, c->nvenc ? ":out_color_matrix=bt709" : "");
    AVFilterContext *convert;
    TRY(avfilter_graph_create_filter(&convert, scale, "convert", options, NULL, o->graph));
    TRY(avfilter_graph_create_filter(&o->sink, sink, "output", NULL, NULL, o->graph));
    TRY(avfilter_link(o->source, 0, convert, 0));
    TRY(avfilter_link(convert, 0, o->sink, 0));
    return avfilter_graph_config(o->graph, NULL);
}

static int open_encoder(const Config *c, Output *o, unsigned w, unsigned h) {
    const char *name = c->nvenc ? (c->hevc ? "hevc_nvenc" : "h264_nvenc")
                                : (c->hevc ? "hevc_vulkan" : "h264_vulkan");
    const AVCodec *codec = avcodec_find_encoder_by_name(name);
    if (!codec)
        return AVERROR_ENCODER_NOT_FOUND;
    AVCodecContext *enc = o->encoder = avcodec_alloc_context3(codec);
    if (!enc)
        return AVERROR(ENOMEM);
    AVBufferRef *pool = av_buffersink_get_hw_frames_ctx(o->sink);
    if (!pool)
        return AVERROR(ENOTSUP);
    const AVHWFramesContext *frames = (AVHWFramesContext *)pool->data;
    if (frames->sw_format != AV_PIX_FMT_NV12)
        return AVERROR(ENOTSUP);
    if (!c->nvenc) {
        const AVVulkanFramesContext *vk = frames->hwctx;
        if (vk->format[0] != VK_FORMAT_G8_B8R8_2PLANE_420_UNORM ||
            !(vk->usage & VK_IMAGE_USAGE_VIDEO_ENCODE_SRC_BIT_KHR))
            return AVERROR(ENOTSUP);
    }
    enc->hw_frames_ctx = av_buffer_ref(pool);
    if (!enc->hw_frames_ctx)
        return AVERROR(ENOMEM);
    enc->pix_fmt = frames->format;
    enc->profile = c->hevc ? AV_PROFILE_HEVC_MAIN : AV_PROFILE_H264_HIGH;
    enc->width = w;
    enc->height = h;
    enc->time_base = (AVRational){1, c->fps};
    enc->framerate = (AVRational){c->fps, 1};
    enc->sample_aspect_ratio = (AVRational){1, 1};
    enc->colorspace = AVCOL_SPC_BT709;
    enc->color_primaries = AVCOL_PRI_BT709;
    enc->color_trc = AVCOL_TRC_BT709;
    enc->color_range = AVCOL_RANGE_MPEG;
    enc->gop_size = c->fps;
    enc->max_b_frames = 0;
    enc->bit_rate = c->bitrate * 1000LL;
    enc->rc_max_rate = c->max_bitrate * 1000LL;
    enc->rc_buffer_size = enc->bit_rate / 5;
    enc->flags |= AV_CODEC_FLAG_LOW_DELAY;
    TRY(av_opt_set(enc->priv_data, "tune", "ll", 0));
    TRY(av_opt_set(enc->priv_data, c->nvenc ? "rc" : "rc_mode", "vbr", 0));
    // Let each encoder finish the previous frame while we submit the next crop.
    TRY(av_opt_set_int(enc->priv_data, c->nvenc ? "delay" : "async_depth", 2, 0));
    if (c->nvenc) {
        TRY(av_opt_set(enc->priv_data, "preset", "p3", 0));
        TRY(av_opt_set_int(enc->priv_data, "zerolatency", 1, 0));
        TRY(av_opt_set_int(enc->priv_data, "no-scenecut", 1, 0));
    } else {
        TRY(av_opt_set_int(enc->priv_data, "idr_interval", 0, 0));
    }
    return avcodec_open2(enc, codec, NULL);
}

// The muxer flushes once per access unit. A short last group is padded with TS
// null packets, keeping SRT messages aligned without waiting for another frame.
static int send_ts(void *opaque, const uint8_t *data, int size) {
    Output *o = opaque;
    if (size % 188)
        return AVERROR_INVALIDDATA;
    for (int i = 0; i < size && o->client != SRT_INVALID_SOCK && !o->waiting_for_key; i += 1316) {
        const uint8_t *chunk = data + i;
        uint8_t padded[1316];
        if (size - i < 1316) {
            memcpy(padded, chunk, size - i);
            for (int n = size - i; n < 1316; n += 188) {
                memcpy(padded + n, "\x47\x1f\xff\x10", 4);
                memset(padded + n + 4, 0xff, 184);
            }
            chunk = padded;
        }
        // Nonblocking: a backed-up receiver reconnects at a fresh keyframe.
        if (srt_send(o->client, (const char *)chunk, 1316) != 1316) {
            srt_close(o->client);
            o->client = SRT_INVALID_SOCK;
        }
    }
    return size;
}

static int open_mux(Output *o) {
    TRY(avformat_alloc_output_context2(&o->mux, NULL, "mpegts", NULL));
    AVStream *stream = avformat_new_stream(o->mux, NULL);
    if (!stream)
        return AVERROR(ENOMEM);
    TRY(avcodec_parameters_from_context(stream->codecpar, o->encoder));
    stream->time_base = (AVRational){1, 90000};
    stream->avg_frame_rate = o->encoder->framerate;
    uint8_t *buf = av_malloc(1316);
    if (!buf)
        return AVERROR(ENOMEM);
    o->mux->pb = avio_alloc_context(buf, 1316, 1, o, NULL, send_ts, NULL);
    if (!o->mux->pb) {
        av_free(buf);
        return AVERROR(ENOMEM);
    }
    o->mux->flags |= AVFMT_FLAG_CUSTOM_IO | AVFMT_FLAG_FLUSH_PACKETS;
    o->mux->max_delay = 0;
    o->mux->avoid_negative_ts = AVFMT_AVOID_NEG_TS_DISABLED;
    TRY(av_opt_set_int(o->mux->priv_data, "mpegts_copyts", 1, 0));
    return avformat_write_header(o->mux, NULL);
}

int bw_output(Pipeline *p, const char *name, unsigned x, unsigned y, unsigned w, unsigned h) {
    Output *o = av_mallocz(sizeof(*o));
    if (!o)
        return AVERROR(ENOMEM);
    int ret = av_dynarray_add_nofree(&p->outputs, &p->count, o);
    if (ret < 0) {
        av_free(o);
        return ret;
    }
    o->client = SRT_INVALID_SOCK;
    o->name = av_strdup(name);
    if (!o->name)
        return AVERROR(ENOMEM);
    o->x = x;
    o->y = y;
    TRY(open_filter(p, o, w, h));
    TRY(open_encoder(&p->config, o, w, h));
    return open_mux(o);
}

static Output *lookup(Pipeline *p, const char *name) {
    for (int i = 0; name && i < p->count; i++)
        if (!strcmp(p->outputs[i]->name, name))
            return p->outputs[i];
    return NULL;
}

// libsrt runs this during the handshake. Routing is immutable after listen.
static int allow_id(void *opaque, SRTSOCKET sock, int version,
                    const struct sockaddr *peer, const char *id) {
    (void)sock;
    (void)version;
    (void)peer;
    return lookup(opaque, id) ? 0 : -1;
}

int bw_listen(Pipeline *p, const char *ip, uint16_t port, int latency,
              const uint8_t *secret, int length) {
    TRY(srt_startup());
    p->srt_started = true;
    SRTSOCKET s = p->listener = srt_create_socket();
    TRY(s);
    int yes = 1, no = 0, keylen = 16;
    TRY(srt_setsockflag(s, SRTO_SENDER, &yes, sizeof(yes)));
    TRY(srt_setsockflag(s, SRTO_PASSPHRASE, secret, length));
    TRY(srt_setsockflag(s, SRTO_PBKEYLEN, &keylen, sizeof(keylen)));
    TRY(srt_setsockflag(s, SRTO_ENFORCEDENCRYPTION, &yes, sizeof(yes)));
    TRY(srt_setsockflag(s, SRTO_LATENCY, &latency, sizeof(latency)));
    TRY(srt_setsockflag(s, SRTO_RCVSYN, &no, sizeof(no)));
    TRY(srt_setsockflag(s, SRTO_SNDSYN, &no, sizeof(no)));
    if (strchr(ip, ':')) {
        struct sockaddr_in6 addr = {.sin6_family = AF_INET6, .sin6_port = htons(port)};
        if (inet_pton(AF_INET6, ip, &addr.sin6_addr) != 1)
            return -1;
        TRY(srt_setsockflag(s, SRTO_IPV6ONLY, &no, sizeof(no)));
        TRY(srt_bind(s, (struct sockaddr *)&addr, sizeof(addr)));
    } else {
        struct sockaddr_in addr = {.sin_family = AF_INET, .sin_port = htons(port)};
        if (inet_pton(AF_INET, ip, &addr.sin_addr) != 1)
            return -1;
        TRY(srt_bind(s, (struct sockaddr *)&addr, sizeof(addr)));
    }
    TRY(srt_listen_callback(s, allow_id, p));
    TRY(srt_listen(s, 64));
    p->poll = srt_epoll_create();
    TRY(p->poll);
    int events = SRT_EPOLL_IN | SRT_EPOLL_ERR;
    return srt_epoll_add_usock(p->poll, s, &events);
}

static int accept_clients(Pipeline *p) {
    // Bound handshake work per tick, including under repeated reconnects.
    for (int i = 0; i < p->count; i++) {
        SRT_EPOLL_EVENT event;
        int n = srt_epoll_uwait(p->poll, &event, 1, 0);
        if (!n)
            break;
        if (n < 0 || (event.events & SRT_EPOLL_ERR))
            return AVERROR(EIO);
        SRTSOCKET s = srt_accept(p->listener, NULL, NULL);
        if (s == SRT_INVALID_SOCK) {
            if (srt_getlasterror(NULL) == SRT_EASYNCRCV)
                break;
            return AVERROR(EIO);
        }
        char id[513] = {0};
        int len = sizeof(id), no = 0;
        Output *o = NULL;
        if (srt_getsockflag(s, SRTO_STREAMID, id, &len) == 0 &&
            len > 0 && len <= 512 && (int)strlen(id) == len &&
            srt_setsockflag(s, SRTO_SNDSYN, &no, sizeof(no)) == 0)
            o = lookup(p, id);
        if (!o) {
            srt_close(s);
            continue;
        }
        // Only a completed, encrypted handshake can replace the old socket.
        if (o->client != SRT_INVALID_SOCK)
            srt_close(o->client);
        o->client = s;
        o->waiting_for_key = true;
    }
    return 0;
}

static int submit(Output *o, AVFrame *input, AVFrame *filtered) {
    input->crop_left = o->x;
    input->crop_top = o->y;
    input->crop_right = input->width - o->x - o->encoder->width;
    input->crop_bottom = input->height - o->y - o->encoder->height;
    TRY(av_buffersrc_add_frame_flags(o->source, input, AV_BUFFERSRC_FLAG_KEEP_REF));
    TRY(av_buffersink_get_frame(o->sink, filtered));
    filtered->crop_left = filtered->crop_right = filtered->crop_top = filtered->crop_bottom = 0;
    filtered->sample_aspect_ratio = (AVRational){1, 1};
    // The common GOP cadence keeps IDRs aligned; forcing them bypasses Vulkan
    // rate-control state on FFmpeg 9.1 (VUID 08253).
    filtered->pict_type = AV_PICTURE_TYPE_NONE;
    int ret = avcodec_send_frame(o->encoder, filtered);
    av_frame_unref(filtered);
    return ret;
}

static int drain(Output *o, AVPacket *packet) {
    for (;;) {
        int ret = avcodec_receive_packet(o->encoder, packet);
        if (ret == AVERROR(EAGAIN))
            return 0;
        if (ret < 0)
            return ret;
        if (o->waiting_for_key && (packet->flags & AV_PKT_FLAG_KEY)) {
            TRY(av_opt_set(o->mux->priv_data, "mpegts_flags", "+resend_headers", 0));
            o->waiting_for_key = false;
        }
        av_packet_rescale_ts(packet, o->encoder->time_base, o->mux->streams[0]->time_base);
        packet->stream_index = 0;
        ret = av_write_frame(o->mux, packet);
        av_packet_unref(packet);
        if (ret < 0)
            return ret;
    }
}

int bw_encode(Pipeline *p, int64_t tick) {
    AVVkFrame *vk = (AVVkFrame *)p->canvas->data[0];
    // Matches the layout transition and timeline signal in Pipeline::submit.
    vk->sem_value[0]++;
    vk->layout[0] = p->cuda ? VK_IMAGE_LAYOUT_GENERAL : VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL;
    vk->access[0] = VK_ACCESS_2_COLOR_ATTACHMENT_WRITE_BIT;
    if (p->poll >= 0)
        TRY(accept_clients(p));
    AVFrame *input = p->canvas;
    if (p->cuda) {
        // One GPU-local transfer of the full composite, shared by every scale_cuda filter.
        TRY(av_hwframe_transfer_data(p->cuda, input, 0));
        input = p->cuda;
    }
    input->pts = tick;
    input->duration = 1;
    input->colorspace = AVCOL_SPC_BT709;
    input->color_range = AVCOL_RANGE_JPEG;
    input->sample_aspect_ratio = (AVRational){1, 1};
    for (int i = 0; i < p->count; i++)
        TRY(submit(p->outputs[i], input, p->filtered));
    for (int i = 0; i < p->count; i++)
        TRY(drain(p->outputs[i], p->packet));
    return 0;
}

void bw_close(Pipeline *p) {
    if (!p)
        return;
    if (p->poll >= 0)
        srt_epoll_release(p->poll);
    if (p->listener != SRT_INVALID_SOCK)
        srt_close(p->listener);
    for (int i = 0; i < p->count; i++)
        if (p->outputs[i]->client != SRT_INVALID_SOCK)
            srt_close(p->outputs[i]->client);
    if (p->srt_started)
        srt_cleanup();
    // Release the last in-flight bitstream buffers before destroying the shared device.
    for (int i = 0; i < p->count; i++) {
        AVCodecContext *enc = p->outputs[i]->encoder;
        if (enc && avcodec_is_open(enc) && avcodec_send_frame(enc, NULL) >= 0) {
            while (avcodec_receive_packet(enc, p->packet) >= 0)
                av_packet_unref(p->packet);
        }
    }
    vkDeviceWaitIdle(p->config.device);
    for (int i = 0; i < p->count; i++) {
        Output *o = p->outputs[i];
        if (o->mux && o->mux->pb) {
            av_freep(&o->mux->pb->buffer);
            avio_context_free(&o->mux->pb);
        }
        avformat_free_context(o->mux);
        avcodec_free_context(&o->encoder);
        avfilter_graph_free(&o->graph);
        av_free(o->name);
        av_free(o);
    }
    av_free(p->outputs);
    av_packet_free(&p->packet);
    av_frame_free(&p->filtered);
    av_frame_free(&p->cuda);
    av_frame_free(&p->canvas);
    av_free((void *)p->config.extensions);
    av_free(p);
}

#include <pipewire/pipewire.h>
#include <pthread.h>
#include <spa/param/audio/format-utils.h>
#include <spa/param/props.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>

static pthread_once_t pw_init_once = PTHREAD_ONCE_INIT;

static void init_pipewire(void)
{
    pw_init(NULL, NULL);
}

struct MicHooks {
    void (*fill)(void *, float *, int);
    void (*streaming)(void *, int);
    void (*muted)(void *, int);
    void (*format_ok)(void *, int);
};

struct MicClient {
    struct spa_list link;
    uint32_t id;
};

struct MicRun {
    struct pw_stream *stream;
    void *user;
    struct MicHooks hooks;
    uint32_t rate;
    int broken;
    int closing;
    int streaming;
    struct spa_list clients;
};

static void report_streaming(struct MicRun *run, int on)
{
    run->streaming = on;
    if (run->hooks.streaming)
        run->hooks.streaming(run->user, on && !spa_list_is_empty(&run->clients));
}

/* A running source can remain in the playback graph without a recorder.
 * The adapter owns actual client links; the daemon still owns capture. */
static int is_closing(const struct MicRun *run)
{
    return __atomic_load_n(&run->closing, __ATOMIC_ACQUIRE) != 0;
}

static void on_global(void *data, uint32_t id, uint32_t permissions,
    const char *type, uint32_t version, const struct spa_dict *props)
{
    struct MicRun *run = data;
    struct MicClient *client;
    (void)permissions;
    (void)version;
    const char *output;
    uint32_t node_id;
    if (is_closing(run) || !props || strcmp(type, PW_TYPE_INTERFACE_Link) != 0) return;
    output = spa_dict_lookup(props, PW_KEY_LINK_OUTPUT_NODE);
    node_id = pw_stream_get_node_id(run->stream);
    if (!output || node_id == PW_ID_ANY || strtoul(output, NULL, 10) != node_id) return;
    client = calloc(1, sizeof(*client));
    if (!client) return;
    client->id = id;
    spa_list_append(&run->clients, &client->link);
    report_streaming(run, run->streaming);
}

static void on_global_remove(void *data, uint32_t id)
{
    struct MicRun *run = data;
    struct MicClient *client, *tmp;
    spa_list_for_each_safe(client, tmp, &run->clients, link) {
        if (client->id != id) continue;
        spa_list_remove(&client->link);
        free(client);
        report_streaming(run, run->streaming);
        break;
    }
}

static void report_muted(struct MicRun *run, int on)
{
    if (run->hooks.muted) run->hooks.muted(run->user, on);
}

static void report_format(struct MicRun *run, int ok)
{
    if (run->hooks.format_ok) run->hooks.format_ok(run->user, ok);
}

static void on_state(void *data, enum pw_stream_state old, enum pw_stream_state state, const char *error)
{
    struct MicRun *run = data;
    if (is_closing(run)) return;
    report_streaming(run, state == PW_STREAM_STATE_STREAMING);
    if (state == PW_STREAM_STATE_ERROR
        || (state == PW_STREAM_STATE_UNCONNECTED
            && (old == PW_STREAM_STATE_PAUSED || old == PW_STREAM_STATE_STREAMING))) {
        run->broken = 1;
        if (error && *error)
            fprintf(stderr, "fleetpodsd: microphone source failed: %s\n", error);
    }
}

static void on_control(void *data, uint32_t id, const struct pw_stream_control *control)
{
    struct MicRun *run = data;
    if (is_closing(run)) return;
    if (id == SPA_PROP_mute && control && control->n_values && control->values)
        report_muted(run, control->values[0] != 0.0f);
}

static void on_format(void *data, uint32_t id, const struct spa_pod *param)
{
    struct MicRun *run = data;
    struct spa_audio_info_raw format;
    if (is_closing(run) || id != SPA_PARAM_Format) return;
    if (!param) {
        report_format(run, 0);
        return;
    }
    memset(&format, 0, sizeof format);
    if (spa_format_audio_raw_parse(param, &format) < 0 || format.channels != 1
        || format.format != SPA_AUDIO_FORMAT_F32 || format.rate != run->rate) {
        report_format(run, 0);
        return;
    }
    report_format(run, 1);
}

static void on_process(void *data)
{
    struct MicRun *run = data;
    struct pw_buffer *buffer = pw_stream_dequeue_buffer(run->stream);
    struct spa_data *plane;
    float *samples;
    uint32_t capacity, count;
    if (!buffer || !buffer->buffer || !buffer->buffer->n_datas) return;
    plane = &buffer->buffer->datas[0];
    if (!plane->data || !plane->chunk) {
        pw_stream_queue_buffer(run->stream, buffer);
        return;
    }
    samples = (float *)plane->data;
    capacity = plane->maxsize / sizeof(float);
    count = buffer->requested && buffer->requested < capacity ? (uint32_t)buffer->requested : capacity;
    if (is_closing(run)) {
        memset(samples, 0, count * sizeof(float));
    } else if (run->hooks.fill) {
        run->hooks.fill(run->user, samples, (int)count);
    }
    plane->chunk->offset = 0;
    plane->chunk->stride = sizeof(float);
    plane->chunk->size = count * sizeof(float);
    pw_stream_queue_buffer(run->stream, buffer);
}

static void pause_for_retry(const int *stop)
{
    int left = 5000;
    while (left > 0 && !__atomic_load_n(stop, __ATOMIC_ACQUIRE)) {
        struct timespec slice = {.tv_sec = 0, .tv_nsec = 200000000L};
        nanosleep(&slice, NULL);
        left -= 200;
    }
}

static void close_attempt(struct pw_stream *stream, struct pw_core *core, struct pw_context *context,
    struct pw_loop *loop)
{
    if (stream) pw_stream_destroy(stream);
    if (core) pw_core_disconnect(core);
    if (context) pw_context_destroy(context);
    if (loop) pw_loop_destroy(loop);
}

/* One PipeWire connection. Returns 0 when the caller should try again. */
static int run_once(const char *name, const char *description, const char *address, uint32_t rate,
    void *user, const struct MicHooks *hooks, int *stop)
{
    struct pw_loop *loop;
    struct pw_context *context;
    struct pw_core *core;
    struct pw_properties *props;
    struct pw_stream_events events;
    struct pw_registry *registry = NULL;
    struct spa_hook registry_listener = {0}, stream_listener = {0};
    int stream_hooked = 0;
    int registry_hooked = 0;
    int connected = 0;
    const struct pw_registry_events registry_events = {
        .version = PW_VERSION_REGISTRY_EVENTS,
        .global = on_global,
        .global_remove = on_global_remove,
    };
    struct MicRun run;
    uint8_t pod_buffer[1024];
    struct spa_pod_builder builder;
    struct spa_audio_info_raw info;
    const struct spa_pod *params[1];
    loop = pw_loop_new(NULL);
    if (!loop) return 0;
    context = pw_context_new(loop, NULL, 0);
    core = context ? pw_context_connect(context, NULL, 0) : NULL;
    if (!core) {
        fprintf(stderr, "fleetpodsd: microphone source did not connect\n");
        close_attempt(NULL, core, context, loop);
        return 0;
    }
    if (!description || !*description) description = "AirPods";
    props = pw_properties_new(
        PW_KEY_NODE_NAME, name,
        PW_KEY_NODE_DESCRIPTION, description,
        PW_KEY_NODE_NICK, description,
        PW_KEY_MEDIA_CLASS, "Audio/Source",
        PW_KEY_MEDIA_TYPE, "Audio",
        PW_KEY_MEDIA_CATEGORY, "Capture",
        PW_KEY_MEDIA_ROLE, "Communication",
        PW_KEY_NODE_VIRTUAL, "false",
        "node.want-driver", "true",
        PW_KEY_NODE_LATENCY, "1/100",
        "priority.session", "0",
        "api.bluez5.address", address,
        NULL);
    memset(&events, 0, sizeof events);
    events.version = PW_VERSION_STREAM_EVENTS;
    events.state_changed = on_state;
    events.control_info = on_control;
    events.param_changed = on_format;
    events.process = on_process;
    memset(&run, 0, sizeof run);
    spa_list_init(&run.clients);
    run.user = user;
    run.hooks = *hooks;
    run.rate = rate;
    /* Stream binding and client-link observations share one ordered connection. */
    run.stream = pw_stream_new(core, name, props);
    if (!run.stream) {
        fprintf(stderr, "fleetpodsd: microphone source did not connect\n");
        close_attempt(run.stream, core, context, loop);
        return 0;
    }
    pw_stream_add_listener(run.stream, &stream_listener, &events, &run);
    stream_hooked = 1;
    memset(&info, 0, sizeof info);
    info.format = SPA_AUDIO_FORMAT_F32;
    info.rate = rate;
    info.channels = 1;
    info.position[0] = SPA_AUDIO_CHANNEL_MONO;
    builder = SPA_POD_BUILDER_INIT(pod_buffer, sizeof pod_buffer);
    params[0] = spa_format_audio_raw_build(&builder, SPA_PARAM_EnumFormat, &info);
    if (pw_stream_connect(run.stream, PW_DIRECTION_OUTPUT, PW_ID_ANY,
            PW_STREAM_FLAG_MAP_BUFFERS | PW_STREAM_FLAG_RT_PROCESS, params, 1) < 0) {
        fprintf(stderr, "fleetpodsd: microphone source did not connect\n");
        goto cleanup;
    }
    connected = 1;
    registry = pw_core_get_registry(core, PW_VERSION_REGISTRY, 0);
    if (!registry) goto cleanup;
    pw_registry_add_listener(registry, &registry_listener, &registry_events, &run);
    registry_hooked = 1;
    while (!__atomic_load_n(stop, __ATOMIC_ACQUIRE) && !run.broken)
        pw_loop_iterate(loop, 200);

cleanup:
    __atomic_store_n(&run.closing, 1, __ATOMIC_RELEASE);
    if (registry_hooked) spa_hook_remove(&registry_listener);
    if (registry) pw_proxy_destroy((struct pw_proxy *)registry);
    if (stream_hooked) spa_hook_remove(&stream_listener);
    while (!spa_list_is_empty(&run.clients)) {
        struct MicClient *client = spa_list_first(&run.clients, struct MicClient, link);
        spa_list_remove(&client->link);
        free(client);
    }
    close_attempt(run.stream, core, context, loop);
    if (connected) {
        report_streaming(&run, 0);
        report_format(&run, 0);
    }
    return __atomic_load_n(stop, __ATOMIC_ACQUIRE) ? 1 : 0;
}

void mic_source_run(const char *name, const char *description, const char *address, uint32_t rate,
    void *user, const struct MicHooks *hooks, int *stop)
{
    if (!name || !address || !rate || !user || !hooks || !hooks->fill || !stop) return;
    pthread_once(&pw_init_once, init_pipewire);
    while (!__atomic_load_n(stop, __ATOMIC_ACQUIRE)) {
        if (run_once(name, description, address, rate, user, hooks, stop)) break;
        if (__atomic_load_n(stop, __ATOMIC_ACQUIRE)) break;
        fprintf(stderr, "fleetpodsd: microphone source retrying\n");
        pause_for_retry(stop);
    }
}

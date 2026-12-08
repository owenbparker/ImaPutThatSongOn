/*
 * SCC Replay Channel: an OBS source that shows a replay channel (A, B, ...) from the SCC Replay
 * app, usually running on a separate replay PC.
 *
 * Transport (per source):
 *   hevc  - live HEVC MPEG-TS from http://<pc>:<port>/stream/<ch>.ts, played by OBS's own media
 *           source with hardware decoding. Works on any network.
 *   raw   - uncompressed NV12 frames over TCP (<port>+7). Exact pixels, needs 10 GbE.
 *   local - like raw, over this PC's loopback (SCC Replay on the same PC as OBS).
 *
 * The visible source is a wrapper that owns one private child source (ffmpeg_source for hevc, the
 * hidden scc_replay_raw source for raw/local) and draws it.
 */

#include <obs-module.h>
#include <util/platform.h>
#include <util/bmem.h>
#include <util/dstr.h>
#include <string.h>
#include <stdio.h>
#include <stdlib.h>

#ifdef _WIN32
#define WIN32_LEAN_AND_MEAN
#include <winsock2.h>
#include <ws2tcpip.h>
#include <windows.h>
typedef SOCKET sock_t;
#define BAD_SOCK INVALID_SOCKET
#define sock_close closesocket
#else
#include <sys/types.h>
#include <sys/socket.h>
#include <sys/select.h>
#include <netdb.h>
#include <netinet/in.h>
#include <netinet/tcp.h>
#include <fcntl.h>
#include <unistd.h>
#include <errno.h>
#include <pthread.h>
typedef int sock_t;
#define BAD_SOCK (-1)
#define sock_close close
#endif

OBS_DECLARE_MODULE()

MODULE_EXPORT const char *obs_module_description(void)
{
	return "SCC Replay Channel: replay channels from the SCC Replay app as an OBS source";
}

#define PLUGIN_VERSION "0.1.0"
#define DEFAULT_PORT 8790

/* ------------------------------------------------------------------ sockets */

static void net_init(void)
{
#ifdef _WIN32
	WSADATA w;
	WSAStartup(MAKEWORD(2, 2), &w);
#endif
}

static void sock_timeouts(sock_t s, int ms)
{
#ifdef _WIN32
	DWORD t = (DWORD)ms;
	setsockopt(s, SOL_SOCKET, SO_RCVTIMEO, (const char *)&t, sizeof(t));
	setsockopt(s, SOL_SOCKET, SO_SNDTIMEO, (const char *)&t, sizeof(t));
#else
	struct timeval tv = {ms / 1000, (ms % 1000) * 1000};
	setsockopt(s, SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof(tv));
	setsockopt(s, SOL_SOCKET, SO_SNDTIMEO, &tv, sizeof(tv));
#endif
}

static void sock_blocking(sock_t s, bool blocking)
{
#ifdef _WIN32
	u_long nb = blocking ? 0 : 1;
	ioctlsocket(s, FIONBIO, &nb);
#else
	int f = fcntl(s, F_GETFL, 0);
	fcntl(s, F_SETFL, blocking ? (f & ~O_NONBLOCK) : (f | O_NONBLOCK));
#endif
}

/* Connect with a timeout so an unreachable PC never freezes OBS. */
static sock_t tcp_connect(const char *host, int port, int timeout_ms)
{
	char ps[16];
	snprintf(ps, sizeof(ps), "%d", port);
	struct addrinfo hints = {0}, *res = NULL;
	hints.ai_family = AF_INET;
	hints.ai_socktype = SOCK_STREAM;
	if (getaddrinfo(host, ps, &hints, &res) != 0 || !res)
		return BAD_SOCK;
	sock_t s = socket(res->ai_family, res->ai_socktype, res->ai_protocol);
	if (s == BAD_SOCK) {
		freeaddrinfo(res);
		return BAD_SOCK;
	}
	sock_blocking(s, false);
	int r = connect(s, res->ai_addr, (int)res->ai_addrlen);
	freeaddrinfo(res);
	if (r != 0) {
		fd_set wf, ef;
		FD_ZERO(&wf);
		FD_ZERO(&ef);
		FD_SET(s, &wf);
		FD_SET(s, &ef);
		struct timeval tv = {timeout_ms / 1000, (timeout_ms % 1000) * 1000};
		r = select((int)s + 1, NULL, &wf, &ef, &tv);
		int err = 0;
		socklen_t len = sizeof(err);
		if (r <= 0 || FD_ISSET(s, &ef) ||
		    getsockopt(s, SOL_SOCKET, SO_ERROR, (char *)&err, &len) != 0 || err != 0) {
			sock_close(s);
			return BAD_SOCK;
		}
	}
	sock_blocking(s, true);
	int one = 1;
	setsockopt(s, IPPROTO_TCP, TCP_NODELAY, (const char *)&one, sizeof(one));
	return s;
}

static bool recv_all(sock_t s, uint8_t *buf, size_t n)
{
	size_t got = 0;
	while (got < n) {
		int chunk = (int)((n - got) > (1 << 20) ? (1 << 20) : (n - got));
		int r = recv(s, (char *)buf + got, chunk, 0);
		if (r <= 0)
			return false;
		got += (size_t)r;
	}
	return true;
}

/* Small HTTP GET (HTTP/1.0, server closes). Returns a bmalloc'd body or NULL. */
static char *http_get(const char *host, int port, const char *path, int timeout_ms)
{
	sock_t s = tcp_connect(host, port, timeout_ms);
	if (s == BAD_SOCK)
		return NULL;
	sock_timeouts(s, timeout_ms);
	struct dstr req = {0};
	dstr_printf(&req, "GET %s HTTP/1.0\r\nHost: %s\r\nConnection: close\r\n\r\n", path, host);
	send(s, req.array, (int)req.len, 0);
	dstr_free(&req);
	struct dstr resp = {0};
	char buf[4096];
	int r;
	while ((r = recv(s, buf, sizeof(buf), 0)) > 0 && resp.len < (1 << 20))
		dstr_ncat(&resp, buf, (size_t)r);
	sock_close(s);
	if (!resp.array)
		return NULL;
	char *body = strstr(resp.array, "\r\n\r\n");
	char *out = body ? bstrdup(body + 4) : NULL;
	dstr_free(&resp);
	return out;
}

/* ------------------------------------------------------------------ threads */

#ifdef _WIN32
typedef HANDLE thread_t;
static thread_t thread_start(void *(*fn)(void *), void *arg)
{
	return CreateThread(NULL, 0, (LPTHREAD_START_ROUTINE)(void *)fn, arg, 0, NULL);
}
static void thread_join(thread_t t)
{
	if (t) {
		WaitForSingleObject(t, INFINITE);
		CloseHandle(t);
	}
}
#else
typedef pthread_t thread_t;
static thread_t thread_start(void *(*fn)(void *), void *arg)
{
	pthread_t t;
	pthread_create(&t, NULL, fn, arg);
	return t;
}
static void thread_join(thread_t t)
{
	pthread_join(t, NULL);
}
#endif

/* --------------------------------------------- hidden source: uncompressed feed */

struct raw_src {
	obs_source_t *source;
	char host[256];
	int port;
	char channel[32];
	volatile bool stop;
	volatile sock_t sock;
	thread_t thread;
	char status[256];
	volatile long frames;
};

static void raw_set_status(struct raw_src *r, const char *fmt, const char *arg)
{
	snprintf(r->status, sizeof(r->status), fmt, arg ? arg : "");
}

static void *raw_thread(void *p)
{
	struct raw_src *r = p;
	uint8_t *buf = NULL;
	size_t cap = 0;
	while (!r->stop) {
		raw_set_status(r, "Connecting to %s…", r->host);
		sock_t s = tcp_connect(r->host, r->port, 1500);
		if (s == BAD_SOCK) {
			raw_set_status(r, "Can't reach SCC Replay at %s (uncompressed port). Is the app open?", r->host);
			for (int i = 0; i < 10 && !r->stop; i++)
				os_sleep_ms(100);
			continue;
		}
		r->sock = s;
		char line[64];
		snprintf(line, sizeof(line), "SCCR RAW %s\n", r->channel);
		send(s, line, (int)strlen(line), 0);
		sock_timeouts(s, 3000);
		raw_set_status(r, "Connected to %s (uncompressed)", r->host);
		uint8_t h[32];
		while (!r->stop && recv_all(s, h, 32)) {
			if (memcmp(h, "SCRF", 4) != 0) {
				raw_set_status(r, "%s", "Unexpected data from SCC Replay (update the plugin or the app)");
				break;
			}
			uint32_t v[7];
			memcpy(v, h + 4, sizeof(v));
			uint32_t w = v[0], hh = v[1], len = v[5];
			if (w == 0 || hh == 0 || len != w * hh * 3 / 2 || len > 200u * 1024u * 1024u)
				break;
			if (cap < len) {
				bfree(buf);
				buf = bmalloc(len);
				cap = len;
			}
			if (!recv_all(s, buf, len))
				break;
			struct obs_source_frame f = {0};
			f.width = w;
			f.height = hh;
			f.format = VIDEO_FORMAT_NV12;
			f.data[0] = buf;
			f.data[1] = buf + (size_t)w * hh;
			f.linesize[0] = w;
			f.linesize[1] = w;
			f.timestamp = os_gettime_ns();
			f.full_range = false;
			video_format_get_parameters_for_format(VIDEO_CS_709, VIDEO_RANGE_PARTIAL, VIDEO_FORMAT_NV12,
							       f.color_matrix, f.color_range_min, f.color_range_max);
			obs_source_output_video(r->source, &f);
			r->frames++;
		}
		r->sock = BAD_SOCK;
		sock_close(s);
		if (!r->stop) {
			raw_set_status(r, "Lost the feed from %s, reconnecting…", r->host);
			os_sleep_ms(500);
		}
	}
	bfree(buf);
	obs_source_output_video(r->source, NULL);
	return NULL;
}

static const char *raw_name(void *u)
{
	UNUSED_PARAMETER(u);
	return "SCC Replay (uncompressed feed)";
}

static void *raw_create(obs_data_t *settings, obs_source_t *source)
{
	struct raw_src *r = bzalloc(sizeof(*r));
	r->source = source;
	r->sock = BAD_SOCK;
	snprintf(r->host, sizeof(r->host), "%s", obs_data_get_string(settings, "host"));
	r->port = (int)obs_data_get_int(settings, "raw_port");
	snprintf(r->channel, sizeof(r->channel), "%s", obs_data_get_string(settings, "channel"));
	r->thread = thread_start(raw_thread, r);
	return r;
}

static void raw_destroy(void *p)
{
	struct raw_src *r = p;
	r->stop = true;
	if (r->sock != BAD_SOCK)
		sock_close(r->sock); /* wakes a blocked recv */
	thread_join(r->thread);
	bfree(r);
}

static struct obs_source_info raw_info = {
	.id = "scc_replay_raw",
	.type = OBS_SOURCE_TYPE_INPUT,
	.output_flags = OBS_SOURCE_ASYNC_VIDEO | OBS_SOURCE_DO_NOT_DUPLICATE | OBS_SOURCE_CAP_DISABLED,
	.get_name = raw_name,
	.create = raw_create,
	.destroy = raw_destroy,
};

/* ------------------------------------------------- visible source: SCC Replay Channel */

struct channel_src {
	obs_source_t *source;
	obs_source_t *child;
	char transport[16];
	char host[256];
	char fetch_note[256];
};

static const char *ch_name(void *u)
{
	UNUSED_PARAMETER(u);
	return "SCC Replay Channel";
}

static void ch_drop_child(struct channel_src *c)
{
	if (c->child) {
		obs_source_remove_active_child(c->source, c->child);
		obs_source_release(c->child);
		c->child = NULL;
	}
}

/* Asks the app for its uncompressed port; falls back to port + 7. */
static int fetch_raw_port(const char *host, int port)
{
	int raw = port + 7;
	char *body = http_get(host, port, "/api/channels", 800);
	if (body) {
		obs_data_t *d = obs_data_create_from_json(body);
		if (d) {
			if (obs_data_has_user_value(d, "raw_port"))
				raw = (int)obs_data_get_int(d, "raw_port");
			obs_data_release(d);
		}
		bfree(body);
	}
	return raw;
}

static void ch_update(void *p, obs_data_t *settings)
{
	struct channel_src *c = p;
	const char *transport = obs_data_get_string(settings, "transport");
	const char *host_in = obs_data_get_string(settings, "host");
	const char *channel = obs_data_get_string(settings, "channel");
	int port = (int)obs_data_get_int(settings, "port");
	if (!port)
		port = DEFAULT_PORT;
	if (!channel || !*channel)
		channel = "A";
	bool local = strcmp(transport, "local") == 0;
	const char *host = local ? "127.0.0.1" : host_in;
	snprintf(c->transport, sizeof(c->transport), "%s", transport);
	snprintf(c->host, sizeof(c->host), "%s", host ? host : "");

	ch_drop_child(c);
	if (!host || !*host)
		return;

	struct dstr name = {0};
	dstr_printf(&name, "%s (feed)", obs_source_get_name(c->source));
	obs_data_t *cs = obs_data_create();
	if (strcmp(transport, "hevc") == 0) {
		struct dstr url = {0};
		dstr_printf(&url, "http://%s:%d/stream/%s.ts", host, port, channel);
		obs_data_set_bool(cs, "is_local_file", false);
		obs_data_set_string(cs, "input", url.array);
		obs_data_set_string(cs, "input_format", "mpegts");
		obs_data_set_bool(cs, "hw_decode", true);
		obs_data_set_int(cs, "buffering_mb", 1);
		obs_data_set_int(cs, "reconnect_delay_sec", 1);
		obs_data_set_bool(cs, "close_when_inactive", false);
		obs_data_set_bool(cs, "restart_on_activate", false);
		obs_data_set_bool(cs, "clear_on_media_end", false);
		obs_data_set_string(cs, "ffmpeg_options", "fflags=nobuffer flags=low_delay probesize=1000000 analyzeduration=300000");
		c->child = obs_source_create_private("ffmpeg_source", name.array, cs);
		dstr_free(&url);
	} else {
		obs_data_set_string(cs, "host", host);
		obs_data_set_int(cs, "raw_port", fetch_raw_port(host, port));
		obs_data_set_string(cs, "channel", channel);
		c->child = obs_source_create_private("scc_replay_raw", name.array, cs);
	}
	obs_data_release(cs);
	dstr_free(&name);
	if (c->child)
		obs_source_add_active_child(c->source, c->child);
}

static void *ch_create(obs_data_t *settings, obs_source_t *source)
{
	struct channel_src *c = bzalloc(sizeof(*c));
	c->source = source;
	ch_update(c, settings);
	return c;
}

static void ch_destroy(void *p)
{
	struct channel_src *c = p;
	ch_drop_child(c);
	bfree(c);
}

static void ch_defaults(obs_data_t *s)
{
	obs_data_set_default_string(s, "host", "");
	obs_data_set_default_int(s, "port", DEFAULT_PORT);
	obs_data_set_default_string(s, "channel", "A");
	obs_data_set_default_string(s, "transport", "hevc");
}

static void ch_render(void *p, gs_effect_t *effect)
{
	UNUSED_PARAMETER(effect);
	struct channel_src *c = p;
	if (c->child)
		obs_source_video_render(c->child);
}

static uint32_t ch_width(void *p)
{
	struct channel_src *c = p;
	return c->child ? obs_source_get_width(c->child) : 0;
}

static uint32_t ch_height(void *p)
{
	struct channel_src *c = p;
	return c->child ? obs_source_get_height(c->child) : 0;
}

static void ch_enum(void *p, obs_source_enum_proc_t cb, void *param)
{
	struct channel_src *c = p;
	if (c->child)
		cb(c->source, c->child, param);
}

static const char *media_state_text(enum obs_media_state s)
{
	switch (s) {
	case OBS_MEDIA_STATE_PLAYING:
		return "Receiving (HEVC)";
	case OBS_MEDIA_STATE_OPENING:
		return "Connecting…";
	case OBS_MEDIA_STATE_BUFFERING:
		return "Buffering…";
	case OBS_MEDIA_STATE_ERROR:
		return "Can't open the stream. Is SCC Replay open on that PC, and the address right?";
	case OBS_MEDIA_STATE_ENDED:
	case OBS_MEDIA_STATE_STOPPED:
		return "Stopped, reconnecting…";
	default:
		return "Waiting…";
	}
}

static void status_text(struct channel_src *c, struct dstr *out)
{
	if (!c->child) {
		dstr_copy(out, "Type the replay PC's address.");
		return;
	}
	if (strcmp(c->transport, "hevc") == 0) {
		dstr_copy(out, media_state_text(obs_source_media_get_state(c->child)));
	} else {
		struct raw_src *r = obs_obj_get_data(c->child);
		dstr_copy(out, r ? r->status : "");
	}
	uint32_t w = ch_width(c), h = ch_height(c);
	if (w && h)
		dstr_catf(out, " · %ux%u", w, h);
}

static bool refresh_clicked(obs_properties_t *props, obs_property_t *p, void *data)
{
	UNUSED_PARAMETER(props);
	UNUSED_PARAMETER(p);
	UNUSED_PARAMETER(data);
	return true; /* OBS rebuilds the properties: channel list and status are fetched again */
}

static obs_properties_t *ch_properties(void *p)
{
	struct channel_src *c = p;
	obs_properties_t *props = obs_properties_create();
	obs_property_t *t = obs_properties_add_list(props, "transport", "Transport", OBS_COMBO_TYPE_LIST,
						    OBS_COMBO_FORMAT_STRING);
	obs_property_list_add_string(t, "HEVC (any network, hardware decode)", "hevc");
	obs_property_list_add_string(t, "Uncompressed (needs 10 GbE)", "raw");
	obs_property_list_add_string(t, "Same PC (uncompressed, local)", "local");
	obs_property_set_long_description(t, "HEVC: near-lossless GPU stream, about 2 frames of delay.\n"
					     "Uncompressed: exact pixels, about 1.5 Gbit/s at 1080p60.\n"
					     "Same PC: SCC Replay runs on this PC.");
	obs_properties_add_text(props, "host", "Replay PC address (IP)", OBS_TEXT_DEFAULT);
	obs_properties_add_int(props, "port", "SCC Replay port", 1, 65535, 1);

	obs_property_t *chl = obs_properties_add_list(props, "channel", "Channel", OBS_COMBO_TYPE_LIST,
						      OBS_COMBO_FORMAT_STRING);
	bool got = false;
	obs_data_t *settings = obs_source_get_settings(c->source);
	const char *host = strcmp(obs_data_get_string(settings, "transport"), "local") == 0
				   ? "127.0.0.1"
				   : obs_data_get_string(settings, "host");
	int port = (int)obs_data_get_int(settings, "port");
	if (host && *host) {
		char *body = http_get(host, port ? port : DEFAULT_PORT, "/api/channels", 800);
		if (body) {
			obs_data_t *d = obs_data_create_from_json(body);
			obs_data_array_t *arr = d ? obs_data_get_array(d, "channels") : NULL;
			size_t n = arr ? obs_data_array_count(arr) : 0;
			for (size_t i = 0; i < n; i++) {
				obs_data_t *it = obs_data_array_item(arr, i);
				const char *nm = obs_data_get_string(it, "name");
				struct dstr label = {0};
				dstr_printf(&label, "Channel %s", nm);
				obs_property_list_add_string(chl, label.array, nm);
				dstr_free(&label);
				obs_data_release(it);
				got = true;
			}
			obs_data_array_release(arr);
			obs_data_release(d);
			bfree(body);
		}
	}
	if (!got) {
		obs_property_list_add_string(chl, "Channel A", "A");
		obs_property_list_add_string(chl, "Channel B", "B");
	}
	obs_data_release(settings);

	obs_properties_add_button(props, "refresh", "Refresh channels and status", refresh_clicked);
	struct dstr st = {0};
	status_text(c, &st);
	if (host && *host && !got)
		dstr_cat(&st, "\n(Could not ask SCC Replay for its channels; showing A and B.)");
	obs_property_t *info = obs_properties_add_text(props, "status", st.array ? st.array : "", OBS_TEXT_INFO);
	obs_property_text_set_info_word_wrap(info, true);
	dstr_free(&st);
	obs_properties_add_text(props, "about", "SCC Replay Channel " PLUGIN_VERSION, OBS_TEXT_INFO);
	return props;
}

static struct obs_source_info channel_info = {
	.id = "scc_replay_channel",
	.type = OBS_SOURCE_TYPE_INPUT,
	.output_flags = OBS_SOURCE_VIDEO | OBS_SOURCE_CUSTOM_DRAW | OBS_SOURCE_DO_NOT_DUPLICATE,
	.get_name = ch_name,
	.create = ch_create,
	.destroy = ch_destroy,
	.update = ch_update,
	.get_defaults = ch_defaults,
	.get_properties = ch_properties,
	.video_render = ch_render,
	.get_width = ch_width,
	.get_height = ch_height,
	.enum_active_sources = ch_enum,
	.enum_all_sources = ch_enum,
	.icon_type = OBS_ICON_TYPE_MEDIA,
};

bool obs_module_load(void)
{
	net_init();
	obs_register_source(&raw_info);
	obs_register_source(&channel_info);
	blog(LOG_INFO, "[scc-replay] SCC Replay Channel %s loaded", PLUGIN_VERSION);
	return true;
}

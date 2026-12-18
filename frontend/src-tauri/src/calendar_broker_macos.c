#include <dispatch/dispatch.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>
#include <xpc/xpc.h>

static bool authenticate_peer(xpc_connection_t connection, const char *requirement) {
    if (__builtin_available(macOS 12.0, *)) {
        return xpc_connection_set_peer_code_signing_requirement(connection, requirement) == 0;
    }
    return false;
}

int meetily_calendar_broker_request(const char *service, const char *requirement,
                                    const char *operation, unsigned timeout,
                                    char *response, size_t capacity) {
    if (!__builtin_available(macOS 12.0, *)) return -1;
    if (capacity == 0) return -1;

    dispatch_queue_t queue = dispatch_queue_create("meetily.calendar.reply", DISPATCH_QUEUE_SERIAL);
    dispatch_semaphore_t ready = dispatch_semaphore_create(0);
    xpc_connection_t connection = xpc_connection_create_mach_service(service, queue, 0);
    __block int written = -1;
    __block bool waiting = true;

    if (authenticate_peer(connection, requirement)) {
        xpc_connection_set_event_handler(connection, ^(xpc_object_t event) { (void)event; });
        xpc_connection_resume(connection);
        xpc_object_t request = xpc_dictionary_create(NULL, NULL, 0);
        // The system authenticates inbound messages. Outbound requests contain
        // only the operation, even if someone replaces the registered service.
        xpc_dictionary_set_string(request, "operation", operation);
        xpc_connection_send_message_with_reply(connection, request, queue, ^(xpc_object_t reply) {
            if (!waiting) return;
            if (xpc_get_type(reply) == XPC_TYPE_DICTIONARY) {
                const char *body = xpc_dictionary_get_string(reply, "response");
                if (body != NULL) {
                    size_t length = strnlen(body, capacity);
                    if (length < capacity) {
                        memcpy(response, body, length);
                        written = (int)length;
                    }
                }
            }
            dispatch_semaphore_signal(ready);
        });
        xpc_release(request);
        dispatch_semaphore_wait(ready, dispatch_time(DISPATCH_TIME_NOW, (int64_t)timeout * NSEC_PER_SEC));
        // The callback must stop accessing the caller's buffer before return.
        dispatch_sync(queue, ^{ waiting = false; });
    }
    xpc_connection_cancel(connection);
    xpc_release(connection);
    dispatch_release(ready);
    dispatch_release(queue);
    return written;
}

int meetily_calendar_broker_listen(const char *service, const char *requirement,
                                   char *(*perform)(const char *), void (*destroy)(char *)) {
    if (!__builtin_available(macOS 12.0, *)) return -1;

    dispatch_queue_t queue = dispatch_queue_create("meetily.calendar.credentials", DISPATCH_QUEUE_SERIAL);
    xpc_connection_t listener = xpc_connection_create_mach_service(
        service, queue, XPC_CONNECTION_MACH_SERVICE_LISTENER
    );
    __block uint64_t last_activity = clock_gettime_nsec_np(CLOCK_UPTIME_RAW);
    xpc_connection_set_event_handler(listener, ^(xpc_object_t peer) {
        if (xpc_get_type(peer) != XPC_TYPE_CONNECTION) return;
        if (!authenticate_peer(peer, requirement)) {
            xpc_connection_cancel(peer);
            return;
        }
        xpc_connection_set_target_queue(peer, queue);
        xpc_connection_set_event_handler(peer, ^(xpc_object_t request) {
            if (xpc_get_type(request) != XPC_TYPE_DICTIONARY ||
                xpc_connection_get_euid(peer) != geteuid()) return;
            const char *operation = xpc_dictionary_get_string(request, "operation");
            if (operation == NULL) return;
            xpc_object_t reply = xpc_dictionary_create_reply(request);
            if (reply == NULL) return;
            char *body = perform(operation);
            if (body != NULL) {
                xpc_dictionary_set_string(reply, "response", body);
                destroy(body);
            }
            last_activity = clock_gettime_nsec_np(CLOCK_UPTIME_RAW);
            xpc_connection_send_message(peer, reply);
            xpc_release(reply);
        });
        xpc_connection_resume(peer);
    });
    xpc_connection_resume(listener);

    // The helper has no background work. launchd will start it again on use.
    dispatch_source_t idle = dispatch_source_create(DISPATCH_SOURCE_TYPE_TIMER, 0, 0, queue);
    dispatch_source_set_timer(idle, dispatch_time(DISPATCH_TIME_NOW, 15 * NSEC_PER_SEC),
                              15 * NSEC_PER_SEC, NSEC_PER_SEC);
    dispatch_source_set_event_handler(idle, ^{
        if (clock_gettime_nsec_np(CLOCK_UPTIME_RAW) - last_activity >= 30 * NSEC_PER_SEC) exit(0);
    });
    dispatch_resume(idle);
    dispatch_main();
}

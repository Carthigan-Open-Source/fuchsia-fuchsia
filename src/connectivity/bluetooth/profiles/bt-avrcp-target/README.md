# Bluetooth Profile: AVRCP Target

The AVRCP Target component is the intermediary between the core [AVRCP](https://fuchsia.googlesource.com/fuchsia/+/HEAD/src/connectivity/bluetooth/profiles/bt-avrcp/) component and active media on the device. The component provides a distinct abstraction between the business logic of AVRCP and the state of the currently playing media. AVRCP Target subscribes to updates about registered media sessions and relays the information to the core AVRCP component.

## Build Configuration

Follow the steps for the [AVRCP](https://fuchsia.googlesource.com/fuchsia/+/HEAD/src/connectivity/bluetooth/profiles/bt-avrcp/#build-configuration) build configuration and add `--with //src/connectivity/bluetooth/profiles/bt-avrcp-target` to include AVRCP-Target in your build.

To run the component:

1. `fx shell`
1. `run bt-avrcp-target.cmx`

## Running Tests

AVRCP Target relies on unit tests to validate behavior. To run the tests, add `--with //src/connectivity/bluetooth/profiles/bt-avrcp-target:tests` to your build.

To run the tests:
```
fx test bt-avrcp-target-tests
```

## Inspect

The `bt-avrcp-target` component includes support for
[component inspection](https://fuchsia.dev/fuchsia-src/development/diagnostics/inspect). To view
current state, run `ffx inspect show core/bt-a2dp/bt-avrcp-target`.

### Hierarchy

```
root:
  media_sessions:
    addressed_player_id
    watcher_active: (true / false)
    active_session_id                      # omitted when no active session
    sessions:
      <session_id>:                        # removed when the session is removed
        play_status:
          playback_status
          song_length_ms                   # omitted if unknown
          song_position_ms                 # position at last update; omitted if unknown
          timeline_function:               # omitted if no timeline function received
            subject_time
            reference_time
            subject_delta
            reference_delta
        player_application_settings:
          repeat_status_mode
          shuffle_mode
        media_info:
          track_id                         # monotonic non-zero ID (1..u64::MAX) when metadata present, u64::MAX otherwise
          has_title: (true / false)
          has_artist_name: (true / false)
          has_album_name: (true / false)
          has_track_number: (true / false)
          has_genre: (true / false)
        battery_status
        updates_received
        last_updated                       # monotonic timestamp (ns)
    outstanding_notifications:
      <NotificationEvent>: <count>         # omitted when 0
  avrcp_handler:
    registered: (true / false)
    requests_received
    rejected_requests                      # synchronous rejections only
    fidl_errors
    requests:
      <method_name>: <count>
    recent_commands:                       # last 10 control/state-changing commands
      "0":
        @time                              # boot timestamp (ns)
        request                            # send_command | set_player_application_settings | set_addressed_player
        outcome                            # "ok" or error variant name
        command                            # send_command only
        pressed: (true / false)            # send_command only
        equalizer                          # set_player_application_settings, when set
        repeat_status_mode                 # set_player_application_settings, when set
        shuffle_mode                       # set_player_application_settings, when set
        scan_mode                          # set_player_application_settings, when set
        player_id                          # set_addressed_player only
  battery_client:
    active: (true / false)
    last_status                            # omitted until first update
    updates_received
    errors
```

`rejected_requests` counts synchronous error responses only (it does not include
pending `WatchNotification` responders later evicted with
`RejectedAddressedPlayerChanged` by `clear_notification_responders`).

Raw media metadata strings (`title`, `artist_name`, `album_name`, `track_number`, `genre`) are not
recorded to avoid leaking listening history in feedback reports.

## Code Layout

The code is split into the aforementioned AVRCP-Media abstraction.

## `media` mod

* Responsible for listening to and updating media-related state.
* Processes updates from the currently active MediaSession using the [`fuchsia.media.sessions2`](https://fuchsia.googlesource.com/fuchsia/+/HEAD/sdk/fidl/fuchsia.media.sessions2/) FIDL service.
* Populates the thread-safe `MediaSessions` object with changes in state.
* `MediaSessions` provides an interface to query and modify relevant information about the current session.

## `avrcp_handler mod`

* Registers a new `TargetHandler` using the [`fuchsia.bluetooth.avrcp.PeerManager`](https://fuchsia.googlesource.com/fuchsia/+/HEAD/sdk/fidl/fuchsia.bluetooth.avrcp/controller.fidl) FIDL service.
* Processes requests over the [`fuchsia.bluetooth.avrcp.TargetHandler`](https://fuchsia.googlesource.com/fuchsia/+/HEAD/sdk/fidl/fuchsia.bluetooth.avrcp/target.fidl) FIDL protocol.
* Queries `MediaSessions` to get the latest information about the session.
* Updates AVRCP with status, control, and notification changes.

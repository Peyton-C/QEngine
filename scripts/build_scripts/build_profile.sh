# shellcheck shell=bash disable=SC2034 # the results are the caller's
# build_profile.sh — sourced by new_instance.sh, never run. Works out what a
# build puts into the guest beyond the firmware and the shims every instance
# gets: its profile, MONTERO and the QEngine mods with it. The only place these
# rules live; the qengine CLI reports what this recorded rather than working it
# out again.
#
# | Profile    | MONTERO default | Mods with MONTERO                                     |
# | (none)     | off             | every mod but QEngine's own, in /root/montero/mods     |
# | minimal    | off             | none: the loader alone                                 |
# | desktop    | on              | every mod, in /root/montero/mods                       |
# | ci         | on, required    | qengine-health and those named with --mods, in         |
# |            |                 | $CI_MODS_DIR, which MONTERO_MODS names alone           |
# | ci-minimal | off, refused    | none; the uninstrumented reference                     |
#
# QEngine's own mods are the ones named qengine-*: qengine-health, the health
# probe, which comes with its collector, and qengine-settings, the QEngine entry
# in Engine's Settings. desktop has both; ci has the probe, and the entry only
# when --mods names it, since a CI run leaves Settings alone unless it tests
# them. Both need MONTERO, so turning it off turns them off. The probe goes
# wherever MONTERO can; the entry only into a release in SETTINGS_RELEASES,
# since it finds its place in Engine's own Settings pages at run time and
# those differ between releases.
#
# MPC, Force and MPC Sample take no MONTERO. Their probe is a library preloaded
# into the application itself (shims/qengine-health, the families marked app in
# registry/probes.txt), which desktop and ci include and the others do not. So a
# ci build of theirs is instrumented without MONTERO, and turning MONTERO off
# changes nothing; --mods, which are MONTERO's, are refused.
#
# Each is reported as effective, disabled (the
# profile wants it and MONTERO is overridden off), unsupported (the target
# cannot take it) or not_requested, with the reason.
#
# MONTERO_OVERRIDE is on, off or auto, and is recorded separately from the
# MONTERO that results, so a profile's default is never mistaken for a choice:
# changing the profile drops the old profile's default and keeps an override.
# The order is: the profile's default, then the override, then what the rootfs
# can take (detect_guest.sh), then what the profile requires.
#
# Instances built before profiles record only MONTERO. A plain rebuild keeps
# it as it is. The first time a profile is selected, MONTERO=1 becomes the
# override on and MONTERO=0 becomes auto, since an old --no-montero cannot be
# told from the old default.
#
# Two calls, so the rootfs is only looked at when it matters:
#   resolve_build_profile   inputs below; sets the profile, the override and
#                           whether MONTERO is asked for at all
#   finish_build_plan       after detect_guest, or with MONTERO_CAPABLE set by
#                           hand; sets MONTERO and the mods
# Each returns 1 with PLAN_ERROR_CODE and PLAN_ERROR set on a request it refuses.
#
# Inputs, all optional:
#   ARG_PROFILE         --profile
#   ARG_MONTERO         on (--montero), off (--no-montero), auto (--montero-auto)
#   ARG_MODS_GIVEN      1 when --mods was given, even empty
#   ARG_MODS            its value, names separated by commas or spaces
#   REC_EXISTS          1 when the instance has recorded settings
#   REC_PROFILE, REC_OVERRIDE, REC_MONTERO, REC_CI_MODS   as recorded
#   MODS_ROOT           shims/montero/mods, where mod names are checked
#   ENGINE_BUILDER      1 when the builder is one of the two Engine builders
#   ENGINE_RELEASE      the target's release, from detect_guest, for the
#                       Settings entry
#   HEALTH_PROBE_KIND   the family's probe: app, or montero, the default
#   APP_PROBE_UNAVAILABLE  why the app probe cannot go into this rootfs, from
#                       detect_app_probe; empty when it can

BUILD_PROFILES="minimal desktop ci ci-minimal"
# Build-owned: written by the builder, never by Engine or a user, and outside
# /data, which the data disk hides, and /root/montero, MONTERO's default.
CI_MODS_DIR=/usr/share/qengine/montero-mods
DEFAULT_MODS_DIR=/root/montero/mods
# The Engine releases whose Settings the qengine-settings mod has been fitted
# to and seen working in.
SETTINGS_RELEASES="5.3.0"

_plan_fail() {
    PLAN_ERROR_CODE="$1"
    PLAN_ERROR="$2"
    return 1
}

_plan_warn() {
    PLAN_WARNINGS="${PLAN_WARNINGS:+$PLAN_WARNINGS
}$1"
}

profile_montero_default() {
    case "$1" in desktop|ci) echo 1 ;; *) echo 0 ;; esac
}

# Every mod under MODS_ROOT, by name: a directory holding a .qrc.
available_mods() {
    for _qrc in "${MODS_ROOT:?}"/*/*.qrc; do
        [ -e "$_qrc" ] || continue
        basename "$(dirname "$_qrc")"
    done | sort -u | tr '\n' ' ' | sed 's/ $//'
}

# The same, less QEngine's own: what "every mod" meant before they existed, and
# what build_montero.sh --mods all still builds.
user_mods() {
    for _m in $(available_mods); do
        case "$_m" in qengine-*) ;; *) printf '%s\n' "$_m" ;; esac
    done | tr '\n' ' ' | sed 's/ $//'
}

# A feature's state and reason, for one the profile asks for.
_feature_state() {
    if [ "$MONTERO" = 1 ]; then
        _fs_state=effective; _fs_reason=""
    elif [ "$MONTERO_REQUESTED" = 0 ]; then
        _fs_state=disabled; _fs_reason="MONTERO is off (override $MONTERO_OVERRIDE, from $MONTERO_OVERRIDE_SOURCE)"
    else
        _fs_state=unsupported; _fs_reason="needs MONTERO, and $MONTERO_UNAVAILABLE_REASON"
    fi
}

resolve_build_profile() {
    PLAN_WARNINGS=""
    PLAN_ERROR=""
    PLAN_ERROR_CODE=""

    if [ -n "${ARG_PROFILE:-}" ]; then
        case " $BUILD_PROFILES " in
            *" $ARG_PROFILE "*) ;;
            *) _plan_fail unknown_profile "--profile must be one of: $BUILD_PROFILES (got '$ARG_PROFILE')." || return 1 ;;
        esac
        BUILD_PROFILE="$ARG_PROFILE"
        BUILD_PROFILE_SOURCE=argument
    elif [ -n "${REC_PROFILE:-}" ]; then
        BUILD_PROFILE="$REC_PROFILE"
        BUILD_PROFILE_SOURCE=instance
        case " $BUILD_PROFILES " in
            *" $BUILD_PROFILE "*) ;;
            *) _plan_fail unknown_profile "instance.env records BUILD_PROFILE=$BUILD_PROFILE, which is not one of: $BUILD_PROFILES." || return 1 ;;
        esac
    else
        BUILD_PROFILE=""
        BUILD_PROFILE_SOURCE=none
    fi

    case "${ARG_MONTERO:-}" in
        ''|on|off|auto) ;;
        *) _plan_fail invalid_override "MONTERO's override is on, off or auto (got '$ARG_MONTERO')." || return 1 ;;
    esac
    case "${REC_OVERRIDE:-}" in
        ''|on|off|auto) ;;
        *) _plan_fail invalid_override "instance.env records MONTERO_OVERRIDE=$REC_OVERRIDE; it is on, off or auto." || return 1 ;;
    esac

    # Whether MONTERO_OVERRIDE goes into instance.env. Not for a plain rebuild
    # of an instance from before profiles, whose instance.env stays as it was.
    RECORD_OVERRIDE=1
    if [ -n "${ARG_MONTERO:-}" ]; then
        MONTERO_OVERRIDE="$ARG_MONTERO"
        MONTERO_OVERRIDE_SOURCE=argument
    elif [ -n "${REC_OVERRIDE:-}" ]; then
        MONTERO_OVERRIDE="$REC_OVERRIDE"
        MONTERO_OVERRIDE_SOURCE=instance
    elif [ "${REC_EXISTS:-0}" = 1 ] && [ -n "${REC_MONTERO:-}" ]; then
        if [ "$REC_MONTERO" = 1 ]; then MONTERO_OVERRIDE=on; else MONTERO_OVERRIDE=auto; fi
        if [ -z "$BUILD_PROFILE" ]; then
            MONTERO_OVERRIDE_SOURCE=legacy
            RECORD_OVERRIDE=0
        else
            MONTERO_OVERRIDE_SOURCE=migrated
            if [ "$REC_MONTERO" = 1 ]; then
                _plan_warn "MONTERO=1, recorded before profiles, is kept as the override on."
            else
                _plan_warn "MONTERO=0, recorded before profiles, becomes the override auto, so the $BUILD_PROFILE profile decides. An earlier --no-montero cannot be told from the old default; pass --no-montero to keep MONTERO off."
            fi
        fi
    else
        MONTERO_OVERRIDE=auto
        MONTERO_OVERRIDE_SOURCE=default
        [ -n "$BUILD_PROFILE" ] || RECORD_OVERRIDE=0
    fi

    case "$MONTERO_OVERRIDE" in
        on)  MONTERO_REQUESTED=1; MONTERO_SOURCE=override ;;
        off) MONTERO_REQUESTED=0; MONTERO_SOURCE=override ;;
        *)   MONTERO_REQUESTED="$(profile_montero_default "$BUILD_PROFILE")"
             if [ -n "$BUILD_PROFILE" ]; then MONTERO_SOURCE=profile; else MONTERO_SOURCE=builder; fi ;;
    esac

    # The mods a ci build installs. Asked for, they replace what was recorded;
    # otherwise a ci build keeps its own, and they go with any other profile.
    _mods="$(printf '%s' "${ARG_MODS:-}" | tr ',' ' ' | xargs)"
    if [ "${ARG_MODS_GIVEN:-0}" = 1 ] && [ "$BUILD_PROFILE" != ci ]; then
        _plan_fail mods_need_ci "--mods chooses the mods of a ci build; this build's profile is ${BUILD_PROFILE:-none}." || return 1
    fi
    if [ "${ARG_MODS_GIVEN:-0}" = 1 ]; then
        CI_MODS="$_mods"
    elif [ "$BUILD_PROFILE" = ci ] && [ "${REC_PROFILE:-}" = ci ]; then
        CI_MODS="${REC_CI_MODS:-}"
    else
        CI_MODS=""
        if [ -n "${REC_CI_MODS:-}" ]; then
            _plan_warn "CI_MODS=$REC_CI_MODS applied to the ci profile and is dropped."
        fi
    fi
    if [ -n "$CI_MODS" ]; then
        _known=" $(available_mods) "
        for _m in $CI_MODS; do
            case "$_known" in
                *" $_m "*) ;;
                *) _plan_fail unknown_mod "no mod named '$_m' in shims/montero/mods (there are:$_known)." || return 1 ;;
            esac
        done
    fi

    case "$BUILD_PROFILE" in
        ci-minimal)
            if [ "$MONTERO_REQUESTED" = 1 ]; then
                _plan_fail ci_minimal_instrumented "ci-minimal is the uninstrumented reference and builds without MONTERO, but MONTERO_OVERRIDE is on (from $MONTERO_OVERRIDE_SOURCE). Pass --montero-auto or --no-montero." || return 1
            fi ;;
        ci)
            if [ "$MONTERO_OVERRIDE" = off ] && [ "${HEALTH_PROBE_KIND:-montero}" != app ]; then
                _plan_fail ci_needs_montero "a ci build is instrumented through MONTERO, but MONTERO_OVERRIDE is off (from $MONTERO_OVERRIDE_SOURCE). Pass --montero-auto, or build ci-minimal." || return 1
            fi
            if [ -n "$CI_MODS" ] && [ "${HEALTH_PROBE_KIND:-montero}" = app ]; then
                _plan_fail mods_unsupported "--mods asks for $CI_MODS, and mods need MONTERO, which loads into Engine alone. This firmware's ci build has QEngine's health probe without it; leave --mods out, or pass it empty to drop the recorded ones." || return 1
            fi ;;
    esac
    return 0
}

finish_build_plan() {
    MONTERO_UNAVAILABLE_REASON=""
    if [ "$MONTERO_REQUESTED" = 1 ] || [ -n "$BUILD_PROFILE" ]; then
        if [ "${ENGINE_BUILDER:-0}" != 1 ]; then
            MONTERO_CAPABLE=0
            MONTERO_UNAVAILABLE="this firmware is not built by an Engine builder"
        fi
        if [ "${MONTERO_CAPABLE:-0}" != 1 ]; then
            MONTERO_UNAVAILABLE_REASON="${MONTERO_UNAVAILABLE:-not known to be supported}"
        fi
    fi

    MONTERO=0
    if [ "$MONTERO_REQUESTED" = 1 ]; then
        if [ -z "$MONTERO_UNAVAILABLE_REASON" ]; then
            MONTERO=1
        elif [ "$MONTERO_OVERRIDE" = on ]; then
            _plan_fail montero_unsupported "MONTERO was asked for (override on, from $MONTERO_OVERRIDE_SOURCE), but $MONTERO_UNAVAILABLE_REASON." || return 1
        elif [ "$BUILD_PROFILE" = ci ] && [ "${HEALTH_PROBE_KIND:-montero}" != app ]; then
            _plan_fail instrumentation_unavailable "a ci build needs MONTERO for its instrumentation, but $MONTERO_UNAVAILABLE_REASON. Build ci-minimal for this target." || return 1
        elif [ "$BUILD_PROFILE" != ci ]; then
            _plan_warn "MONTERO is left out: $MONTERO_UNAVAILABLE_REASON."
        fi
    fi

    # QEngine's own mods. The probe: desktop and ci. The Settings entry:
    # desktop, and ci when --mods names it.
    HEALTH_PROBES=not_requested
    HEALTH_PROBES_REASON=""
    SETTINGS_ENTRY=not_requested
    SETTINGS_ENTRY_REASON=""
    _want_settings=0
    case "$BUILD_PROFILE" in
        desktop|ci)
            _feature_state
            HEALTH_PROBES="$_fs_state"
            HEALTH_PROBES_REASON="$_fs_reason"
            if [ "${HEALTH_PROBE_KIND:-montero}" = app ]; then
                HEALTH_PROBES=effective
                HEALTH_PROBES_REASON=""
                if [ -n "${APP_PROBE_UNAVAILABLE:-}" ]; then
                    [ "$BUILD_PROFILE" != ci ] ||
                        _plan_fail instrumentation_unavailable "a ci build needs QEngine's health probe, and $APP_PROBE_UNAVAILABLE. Build ci-minimal for this target." || return 1
                    HEALTH_PROBES=unsupported
                    HEALTH_PROBES_REASON="$APP_PROBE_UNAVAILABLE"
                    _plan_warn "The health probe is left out: $APP_PROBE_UNAVAILABLE."
                fi
            fi ;;
        ci-minimal)
            HEALTH_PROBES_REASON="ci-minimal is the uninstrumented reference" ;;
        minimal)
            HEALTH_PROBES_REASON="minimal adds no probes" ;;
        *)
            HEALTH_PROBES_REASON="a build without a profile adds no probes" ;;
    esac
    case "$BUILD_PROFILE" in
        desktop) _want_settings=1 ;;
        ci) case " $CI_MODS " in *" qengine-settings "*) _want_settings=2 ;; esac
            [ "$_want_settings" = 2 ] || SETTINGS_ENTRY_REASON="ci leaves Settings alone unless --mods names qengine-settings" ;;
    esac
    if [ "$_want_settings" != 0 ]; then
        _feature_state
        SETTINGS_ENTRY="$_fs_state"
        SETTINGS_ENTRY_REASON="$_fs_reason"
        if [ "$SETTINGS_ENTRY" = effective ]; then
            case " $SETTINGS_RELEASES " in
                *" ${ENGINE_RELEASE:-none} "*) ;;
                *) SETTINGS_ENTRY=unsupported
                   SETTINGS_ENTRY_REASON="the Settings entry is fitted to Engine $SETTINGS_RELEASES, and this is ${ENGINE_RELEASE:-an unknown release}" ;;
            esac
        fi
        if [ "$SETTINGS_ENTRY" = unsupported ]; then
            if [ "$_want_settings" = 2 ]; then
                _plan_fail settings_unsupported "--mods asks for qengine-settings, but $SETTINGS_ENTRY_REASON." || return 1
            fi
            _plan_warn "The QEngine entry in Settings is left out: $SETTINGS_ENTRY_REASON."
        fi
    fi

    # The mods: which to build (MONTERO_MODS_LIST, read by build_montero.sh
    # --mods, where "all" is every one but QEngine's own), where they go
    # (MONTERO_MODS_DIR) and whether Engine's MONTERO_MODS names that directory
    # alone.
    INSTALLED_MODS=""
    MONTERO_MODS_LIST=""
    MONTERO_MODS_DIR=""
    MONTERO_MODS_ONLY=0
    if [ "$MONTERO" = 1 ]; then
        case "$BUILD_PROFILE" in
            '')         MONTERO_MODS_LIST=all
                        INSTALLED_MODS="$(user_mods)"
                        MONTERO_MODS_DIR="$DEFAULT_MODS_DIR" ;;
            desktop)    INSTALLED_MODS="$(user_mods) qengine-health"
                        [ "$SETTINGS_ENTRY" != effective ] || INSTALLED_MODS="$INSTALLED_MODS qengine-settings"
                        MONTERO_MODS_DIR="$DEFAULT_MODS_DIR" ;;
            minimal)    MONTERO_MODS_DIR="$DEFAULT_MODS_DIR" ;;
            ci)         INSTALLED_MODS="qengine-health"
                        for _m in $CI_MODS; do
                            case " $INSTALLED_MODS " in *" $_m "*) ;; *) INSTALLED_MODS="$INSTALLED_MODS $_m" ;; esac
                        done
                        MONTERO_MODS_DIR="$CI_MODS_DIR"
                        MONTERO_MODS_ONLY=1 ;;
        esac
        # One name a word, sorted, as available_mods lists them.
        # shellcheck disable=SC2086
        INSTALLED_MODS="$(printf '%s\n' $INSTALLED_MODS | sed '/^$/d' | sort -u | tr '\n' ' ' | sed 's/ $//')"
        [ "$BUILD_PROFILE" = '' ] || MONTERO_MODS_LIST="$INSTALLED_MODS"
    fi
    return 0
}

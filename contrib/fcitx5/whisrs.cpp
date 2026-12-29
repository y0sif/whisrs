#include <cstdint>
#include <memory>
#include <stdexcept>
#include <string>
#include <vector>

#include <dbus_public.h>
#include <fcitx-utils/dbus/objectvtable.h>
#include <fcitx-utils/dbus/servicewatcher.h>
#include <fcitx/addonfactory.h>
#include <fcitx/addonmanager.h>
#include <fcitx/event.h>
#include <fcitx/inputcontext.h>
#include <fcitx/inputpanel.h>
#include <fcitx/instance.h>
#include <fcitx/text.h>
#include <fcitx/userinterface.h>

namespace {
using namespace fcitx;

class Whisrs final : public AddonInstance, public dbus::ObjectVTable<Whisrs> {
public:
    Whisrs(Instance &instance, dbus::Bus &bus) : instance_(instance), watcher_(bus) {
        if (!bus.addObjectVTable("/whisrs", "org.fcitx.Fcitx.Whisrs1", *this)) {
            throw std::runtime_error("Cannot register whisrs D-Bus object");
        }
        ownerWatch_ = watcher_.watchService(
            "org.whisrs.Drafts", [this](const auto &, const auto &, const auto &owner) {
                if (owner != owner_) {
                    watching_ = false;
                    owner_ = owner;
                    clearDraft();
                    focus_.unwatch();
                }
            });
        for (auto type : {EventType::InputContextFocusIn, EventType::InputContextFocusOut,
                          EventType::InputContextDestroyed, EventType::InputContextReset,
                          EventType::InputContextSwitchInputMethod,
                          EventType::InputContextCapabilityChanged,
                          EventType::InputContextUpdatePreedit, EventType::InputContextUpdateUI}) {
            handlers_.push_back(instance_.watchEvent(
                type, EventWatcherPhase::PostInputMethod, [this](Event &event) {
                    if (watching_) {
                        onEvent(static_cast<InputContextEvent &>(event));
                    }
                }));
        }
    }

private:
    bool authorized() const {
        return !owner_.empty() && currentMessage()->sender() == owner_;
    }

    uint64_t watchFocus() {
        if (!authorized()) {
            throw dbus::MethodCallError("org.freedesktop.DBus.Error.AccessDenied",
                                        "Only org.whisrs.Drafts may watch focus");
        }
        setFocus(instance_.lastFocusedInputContext());
        watching_ = true;
        return generation();
    }

    bool update(uint64_t id, const std::string &text, bool commit) {
        if (!authorized() || !watching_ || !id || id != generation()) {
            return false;
        }
        setFocus(instance_.lastFocusedInputContext());
        if (id != generation()) {
            return false;
        }
        if (commit || text.empty()) {
            clearDraft();
            if (id != generation()) {
                return false;
            }
            if (commit && !text.empty()) {
                focus_.get()->commitString(text);
            }
        } else {
            draft_ = text;
            auto *ic = focus_.get();
            ic->inputPanel().setOverlayMessage(Text(text));
            ic->updateUserInterface(UserInterfaceComponent::InputPanel);
        }
        return true;
    }

    uint64_t generation() const { return focus_.isValid() ? serial_ : 0; }

    bool ownsOverlay(InputContext *ic) const {
        return ic == focus_.get() && !draft_.empty() &&
               ic->inputPanel().overlayMessage().toString() == draft_;
    }

    bool usable(InputContext *ic) const {
        const auto flags = ic->capabilityFlags();
        const auto &panel = ic->inputPanel();
        return ic->hasFocus() && !flags.testAny(CapabilityFlag::PasswordOrSensitive) &&
               !flags.test(CapabilityFlag::Disable) && panel.empty() &&
               (panel.overlayMessage().empty() || ownsOverlay(ic));
    }

    // The overlay shares the panel with the active IM. Never reset the panel
    // or clear a message that has since replaced our draft.
    void clearDraft() {
        auto *ic = focus_.get();
        bool clear = ic && ownsOverlay(ic);
        draft_.clear();
        if (clear) {
            ic->inputPanel().setOverlayMessage(Text());
            ic->updateUserInterface(UserInterfaceComponent::InputPanel);
        }
    }

    void setFocus(InputContext *ic, bool invalidate = false) {
        if (ic && !usable(ic)) {
            ic = nullptr;
        }
        if (!invalidate && ic == focus_.get()) {
            return;
        }
        clearDraft();
        focus_.unwatch();
        if (ic) {
            focus_ = ic->watch();
            ++serial_;
        }
        if (watching_) {
            focusChangedTo(owner_, generation());
        }
    }

    void onEvent(InputContextEvent &event) {
        auto *ic = event.inputContext();
        switch (event.type()) {
        case EventType::InputContextFocusOut:
        case EventType::InputContextDestroyed:
            if (ic == focus_.get()) {
                setFocus(nullptr);
            }
            break;
        case EventType::InputContextFocusIn:
            setFocus(ic);
            break;
        default:
            if (ic == instance_.lastFocusedInputContext()) {
                // A reset or IM switch may keep the same context pointer.
                setFocus(ic, event.type() == EventType::InputContextReset ||
                             event.type() == EventType::InputContextSwitchInputMethod);
            }
        }
    }

    FCITX_OBJECT_VTABLE_METHOD(watchFocus, "Watch", "", "t");
    FCITX_OBJECT_VTABLE_METHOD(update, "Update", "tsb", "b");
    FCITX_OBJECT_VTABLE_SIGNAL(focusChanged, "FocusChanged", "t");

    Instance &instance_;
    dbus::ServiceWatcher watcher_;
    std::unique_ptr<dbus::ServiceWatcherEntry> ownerWatch_;
    std::vector<std::unique_ptr<HandlerTableEntry<EventHandler>>> handlers_;
    std::string owner_;
    bool watching_ = false;
    TrackableObjectReference<InputContext> focus_;
    uint64_t serial_ = 0;
    std::string draft_;
};

class WhisrsFactory final : public AddonFactory {
    AddonInstance *create(AddonManager *manager) override {
        auto *bus = manager->addon("dbus")->call<IDBusModule::bus>();
        return bus ? new Whisrs(*manager->instance(), *bus) : nullptr;
    }
};
} // namespace

FCITX_ADDON_FACTORY_V2(whisrs, WhisrsFactory)

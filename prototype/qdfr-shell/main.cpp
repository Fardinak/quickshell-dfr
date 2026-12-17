#include <QByteArray>
#include <QCommandLineOption>
#include <QCommandLineParser>
#include <QCoreApplication>
#include <QObject>
#include <QEventPoint>
#include <QFileInfo>
#include <QGuiApplication>
#include <QImage>
#include <QPointingDevice>
#include <QQmlComponent>
#include <QQmlEngine>
#include <QQuickItem>
#include <QQuickRenderControl>
#include <QQuickRenderTarget>
#include <QQuickWindow>
#include <QSGRendererInterface>
#include <QSocketNotifier>
#include <QTimer>
#include <QtEndian>
#include <QtGui/qpa/qwindowsysteminterface.h>

#include <iostream>

#include <array>
#include <bit>
#include <cerrno>
#include <cmath>
#include <cstring>
#include <deque>
#include <functional>
#include <limits>
#include <memory>
#include <optional>
#include <stdexcept>
#include <unordered_map>

#include <fcntl.h>
#include <sys/mman.h>
#include <sys/socket.h>
#include <sys/un.h>
#include <unistd.h>

namespace {

constexpr int BufferCount = 3;
constexpr int HelloLength = 32;
constexpr int FrameReadyLength = 32;
constexpr int FrameReleaseLength = 16;
constexpr int TouchEventLength = 40;
constexpr quint8 FrameReadyKind = 1;
constexpr quint8 FrameReleaseKind = 2;
constexpr quint8 InputSubscriptionKind = 3;
constexpr quint8 TouchDownKind = 4;
constexpr quint8 TouchMotionKind = 5;
constexpr quint8 TouchUpKind = 6;
constexpr quint8 TouchCancelKind = 7;
constexpr quint8 TouchFrameKind = 8;
constexpr quint32 NoTouchSlot = std::numeric_limits<quint32>::max();
constexpr auto HelloMagic = "QDFRFB01";

quint32 readU32(const char *data)
{
    return qFromLittleEndian<quint32>(data);
}

quint64 readU64(const char *data)
{
    return qFromLittleEndian<quint64>(data);
}

void writeU32(char *data, quint32 value)
{
    qToLittleEndian(value, data);
}

void writeU64(char *data, quint64 value)
{
    qToLittleEndian(value, data);
}

float readFloat(const char *data)
{
    return std::bit_cast<float>(readU32(data));
}

QString systemError(const QString &operation)
{
    return QStringLiteral("%1: %2").arg(operation, QString::fromLocal8Bit(std::strerror(errno)));
}

struct Geometry {
    quint32 width = 0;
    quint32 height = 0;
    quint32 stride = 0;
    quint64 bufferLength = 0;
};

struct ReleaseEvent {
    int bufferIndex = -1;
    quint64 sequence = 0;
    bool presented = false;
};

struct TouchWireEvent {
    quint8 kind = 0;
    quint32 slot = NoTouchSlot;
    quint64 timestampUsec = 0;
    QPointF position;
    std::optional<float> pressure;
    std::optional<float> major;
    std::optional<float> minor;
};

class FramebufferClient final : public QObject
{
public:
    explicit FramebufferClient(const QString &path, QObject *parent = nullptr)
        : QObject(parent)
    {
        connectSocket(path);
        receiveHandshake();
        subscribeInput();
        setNonblocking();

        for (int index = 0; index < BufferCount; ++index)
            available_.push_back(index);

        readNotifier_ = new QSocketNotifier(socket_, QSocketNotifier::Read, this);
        writeNotifier_ = new QSocketNotifier(socket_, QSocketNotifier::Write, this);
        writeNotifier_->setEnabled(false);
        connect(readNotifier_, &QSocketNotifier::activated, this,
                [this](auto...) { readAvailable(); });
        connect(writeNotifier_, &QSocketNotifier::activated, this,
                [this](auto...) { flushWrites(); });
    }

    ~FramebufferClient() override
    {
        if (mapping_ != MAP_FAILED)
            ::munmap(mapping_, mappingLength_);
        if (memoryFd_ >= 0)
            ::close(memoryFd_);
        if (socket_ >= 0)
            ::close(socket_);
    }

    FramebufferClient(const FramebufferClient &) = delete;
    FramebufferClient &operator=(const FramebufferClient &) = delete;

    const Geometry &geometry() const { return geometry_; }

    uchar *bufferData(int index) const
    {
        return static_cast<uchar *>(mapping_) + quint64(index) * geometry_.bufferLength;
    }

    std::optional<int> acquireBuffer()
    {
        if (available_.empty())
            return std::nullopt;
        const int index = available_.front();
        available_.pop_front();
        acquired_[index] = true;
        return index;
    }

    void submit(int index, quint64 sequence)
    {
        if (index < 0 || index >= BufferCount || !acquired_[index])
            throw std::runtime_error("attempted to submit an unowned framebuffer");

        QByteArray message(FrameReadyLength, '\0');
        message[0] = FrameReadyKind;
        message[1] = static_cast<char>(index);
        writeU64(message.data() + 4, sequence);
        writeU32(message.data() + 12, 0);
        writeU32(message.data() + 16, 0);
        writeU32(message.data() + 20, geometry_.width);
        writeU32(message.data() + 24, geometry_.height);

        acquired_[index] = false;
        inFlight_[index] = sequence;
        pendingWrites_.append(message);
        flushWrites();
    }

    std::function<void(const ReleaseEvent &)> releaseReceived;
    std::function<void(const TouchWireEvent &)> touchReceived;
    std::function<void(const QString &)> connectionFailed;

private:
    void connectSocket(const QString &path)
    {
        socket_ = ::socket(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0);
        if (socket_ < 0)
            throw std::runtime_error(systemError(QStringLiteral("socket")).toStdString());

        const QByteArray encodedPath = QFile::encodeName(path);
        if (encodedPath.size() >= static_cast<int>(sizeof(sockaddr_un::sun_path)))
            throw std::runtime_error("framebuffer socket path is too long");

        sockaddr_un address{};
        address.sun_family = AF_UNIX;
        std::memcpy(address.sun_path, encodedPath.constData(), size_t(encodedPath.size() + 1));
        if (::connect(socket_, reinterpret_cast<const sockaddr *>(&address), sizeof(address)) < 0)
            throw std::runtime_error(systemError(QStringLiteral("connect %1").arg(path)).toStdString());
    }

    void receiveHandshake()
    {
        char marker = 0;
        iovec vector{&marker, 1};
        std::array<char, CMSG_SPACE(sizeof(int))> control{};
        msghdr message{};
        message.msg_iov = &vector;
        message.msg_iovlen = 1;
        message.msg_control = control.data();
        message.msg_controllen = control.size();

        ssize_t received;
        do {
            received = ::recvmsg(socket_, &message, MSG_CMSG_CLOEXEC);
        } while (received < 0 && errno == EINTR);
        if (received != 1 || static_cast<quint8>(marker) != 0xfd)
            throw std::runtime_error("invalid shared framebuffer descriptor marker");

        for (cmsghdr *header = CMSG_FIRSTHDR(&message); header;
             header = CMSG_NXTHDR(&message, header)) {
            if (header->cmsg_level == SOL_SOCKET && header->cmsg_type == SCM_RIGHTS
                && header->cmsg_len >= CMSG_LEN(sizeof(int))) {
                std::memcpy(&memoryFd_, CMSG_DATA(header), sizeof(memoryFd_));
                break;
            }
        }
        if (memoryFd_ < 0)
            throw std::runtime_error("daemon did not send a framebuffer descriptor");

        std::array<char, HelloLength> hello{};
        readExact(hello.data(), hello.size());
        if (std::memcmp(hello.data(), HelloMagic, 8) != 0)
            throw std::runtime_error("invalid framebuffer handshake magic");
        if (qFromLittleEndian<quint16>(hello.data() + 8) != 1)
            throw std::runtime_error("unsupported framebuffer protocol version");
        if (static_cast<quint8>(hello[10]) != BufferCount || static_cast<quint8>(hello[11]) != 1)
            throw std::runtime_error("unsupported framebuffer layout or pixel format");

        geometry_.width = readU32(hello.data() + 12);
        geometry_.height = readU32(hello.data() + 16);
        geometry_.stride = readU32(hello.data() + 20);
        geometry_.bufferLength = readU64(hello.data() + 24);
        if (geometry_.width == 0 || geometry_.height == 0
            || geometry_.stride < quint64(geometry_.width) * 4
            || geometry_.bufferLength < quint64(geometry_.stride) * geometry_.height
            || geometry_.bufferLength > std::numeric_limits<size_t>::max() / BufferCount) {
            throw std::runtime_error("daemon supplied inconsistent framebuffer geometry");
        }

        mappingLength_ = size_t(geometry_.bufferLength) * BufferCount;
        mapping_ = ::mmap(nullptr, mappingLength_, PROT_READ | PROT_WRITE, MAP_SHARED, memoryFd_, 0);
        if (mapping_ == MAP_FAILED)
            throw std::runtime_error(systemError(QStringLiteral("mmap framebuffers")).toStdString());
    }

    void subscribeInput()
    {
        std::array<char, FrameReadyLength> subscription{};
        subscription[0] = InputSubscriptionKind;
        subscription[1] = 1;
        writeExact(subscription.data(), subscription.size());
    }

    void readExact(char *destination, size_t length)
    {
        size_t offset = 0;
        while (offset < length) {
            const ssize_t count = ::read(socket_, destination + offset, length - offset);
            if (count > 0) {
                offset += size_t(count);
            } else if (count == 0) {
                throw std::runtime_error("daemon disconnected during handshake");
            } else if (errno != EINTR) {
                throw std::runtime_error(systemError(QStringLiteral("read handshake")).toStdString());
            }
        }
    }

    void writeExact(const char *source, size_t length)
    {
        size_t offset = 0;
        while (offset < length) {
            const ssize_t count = ::send(socket_, source + offset, length - offset, MSG_NOSIGNAL);
            if (count > 0) {
                offset += size_t(count);
            } else if (count == 0) {
                throw std::runtime_error("daemon disconnected during handshake");
            } else if (errno != EINTR) {
                throw std::runtime_error(systemError(QStringLiteral("write handshake")).toStdString());
            }
        }
    }

    void setNonblocking()
    {
        const int flags = ::fcntl(socket_, F_GETFL);
        if (flags < 0 || ::fcntl(socket_, F_SETFL, flags | O_NONBLOCK) < 0)
            throw std::runtime_error(systemError(QStringLiteral("set socket nonblocking")).toStdString());
    }

    void readAvailable()
    {
        std::array<char, 4096> scratch{};
        while (true) {
            const ssize_t count = ::read(socket_, scratch.data(), scratch.size());
            if (count > 0) {
                receiveBuffer_.append(scratch.data(), qsizetype(count));
            } else if (count == 0) {
                fail(QStringLiteral("daemon disconnected; fallback should now be visible"));
                return;
            } else if (errno == EINTR) {
                continue;
            } else if (errno == EAGAIN || errno == EWOULDBLOCK) {
                break;
            } else {
                fail(systemError(QStringLiteral("read framebuffer socket")));
                return;
            }
        }
        parseEvents();
    }

    void parseEvents()
    {
        while (!receiveBuffer_.isEmpty()) {
            const quint8 kind = static_cast<quint8>(receiveBuffer_[0]);
            int length = 0;
            if (kind == FrameReleaseKind)
                length = FrameReleaseLength;
            else if (kind >= TouchDownKind && kind <= TouchFrameKind)
                length = TouchEventLength;
            else {
                fail(QStringLiteral("daemon sent unknown event kind %1").arg(kind));
                return;
            }
            if (receiveBuffer_.size() < length)
                return;
            const QByteArray event = receiveBuffer_.first(length);
            receiveBuffer_.remove(0, length);
            if (kind == FrameReleaseKind)
                parseRelease(event);
            else
                parseTouch(event);
            if (failed_)
                return;
        }
    }

    void parseRelease(const QByteArray &event)
    {
        const int index = static_cast<quint8>(event[1]);
        const quint8 status = static_cast<quint8>(event[2]);
        const quint64 sequence = readU64(event.constData() + 4);
        if (index >= BufferCount || status > 1 || inFlight_[index] != sequence) {
            fail(QStringLiteral("daemon sent an invalid framebuffer release"));
            return;
        }
        inFlight_[index].reset();
        available_.push_back(index);
        if (releaseReceived)
            releaseReceived(ReleaseEvent{index, sequence, status == 0});
    }

    static std::optional<float> optionalFloat(const char *data)
    {
        const float value = readFloat(data);
        return std::isfinite(value) ? std::optional<float>(value) : std::nullopt;
    }

    void parseTouch(const QByteArray &event)
    {
        TouchWireEvent touch;
        touch.kind = static_cast<quint8>(event[0]);
        touch.slot = readU32(event.constData() + 4);
        touch.timestampUsec = readU64(event.constData() + 8);
        const auto x = optionalFloat(event.constData() + 16);
        const auto y = optionalFloat(event.constData() + 20);
        touch.pressure = optionalFloat(event.constData() + 24);
        touch.major = optionalFloat(event.constData() + 28);
        touch.minor = optionalFloat(event.constData() + 32);

        if (touch.kind == TouchDownKind || touch.kind == TouchMotionKind) {
            if (touch.slot == NoTouchSlot || !x || !y) {
                fail(QStringLiteral("daemon sent an invalid positional touch event"));
                return;
            }
            touch.position = QPointF(*x, *y);
        } else if (touch.kind == TouchUpKind) {
            if (touch.slot == NoTouchSlot) {
                fail(QStringLiteral("daemon sent a touch-up without a slot"));
                return;
            }
        } else if (touch.slot != NoTouchSlot) {
            fail(QStringLiteral("daemon sent a frame/cancel event with a slot"));
            return;
        }
        if (touchReceived)
            touchReceived(touch);
    }

    void flushWrites()
    {
        while (writeOffset_ < pendingWrites_.size()) {
            const ssize_t count = ::send(socket_, pendingWrites_.constData() + writeOffset_,
                                         size_t(pendingWrites_.size() - writeOffset_), MSG_NOSIGNAL);
            if (count > 0) {
                writeOffset_ += qsizetype(count);
            } else if (count < 0 && errno == EINTR) {
                continue;
            } else if (count < 0 && (errno == EAGAIN || errno == EWOULDBLOCK)) {
                writeNotifier_->setEnabled(true);
                return;
            } else {
                fail(systemError(QStringLiteral("write framebuffer socket")));
                return;
            }
        }
        pendingWrites_.clear();
        writeOffset_ = 0;
        if (writeNotifier_)
            writeNotifier_->setEnabled(false);
    }

    void fail(const QString &message)
    {
        if (failed_)
            return;
        failed_ = true;
        if (readNotifier_)
            readNotifier_->setEnabled(false);
        if (writeNotifier_)
            writeNotifier_->setEnabled(false);
        if (connectionFailed)
            connectionFailed(message);
    }

    int socket_ = -1;
    int memoryFd_ = -1;
    void *mapping_ = MAP_FAILED;
    size_t mappingLength_ = 0;
    Geometry geometry_;
    std::deque<int> available_;
    std::array<bool, BufferCount> acquired_{};
    std::array<std::optional<quint64>, BufferCount> inFlight_{};
    QByteArray receiveBuffer_;
    QByteArray pendingWrites_;
    qsizetype writeOffset_ = 0;
    QSocketNotifier *readNotifier_ = nullptr;
    QSocketNotifier *writeNotifier_ = nullptr;
    bool failed_ = false;
};

class ShellState final : public QObject
{
    Q_OBJECT
    Q_PROPERTY(QString status READ status WRITE setStatus NOTIFY statusChanged)
    Q_PROPERTY(QString lastGesture READ lastGesture WRITE setLastGesture NOTIFY lastGestureChanged)
    Q_PROPERTY(int activeContacts READ activeContacts WRITE setActiveContacts NOTIFY activeContactsChanged)
    Q_PROPERTY(qulonglong frames READ frames WRITE setFrames NOTIFY framesChanged)

public:
    explicit ShellState(QObject *parent = nullptr) : QObject(parent) { }

    QString status() const { return status_; }
    QString lastGesture() const { return lastGesture_; }
    int activeContacts() const { return activeContacts_; }
    qulonglong frames() const { return frames_; }

    void setStatus(const QString &value)
    {
        if (status_ == value)
            return;
        status_ = value;
        emit statusChanged();
    }

    void setLastGesture(const QString &value)
    {
        if (lastGesture_ == value)
            return;
        lastGesture_ = value;
        qInfo().noquote() << "Qt Quick gesture:" << value;
        emit lastGestureChanged();
    }

    void setActiveContacts(int value)
    {
        if (activeContacts_ == value)
            return;
        activeContacts_ = value;
        emit activeContactsChanged();
    }

    void setFrames(qulonglong value)
    {
        if (frames_ == value)
            return;
        frames_ = value;
        emit framesChanged();
    }

signals:
    void statusChanged();
    void lastGestureChanged();
    void activeContactsChanged();
    void framesChanged();

private:
    QString status_ = QStringLiteral("direct mmap · starting");
    QString lastGesture_ = QStringLiteral("no gesture yet");
    int activeContacts_ = 0;
    qulonglong frames_ = 0;
};

class ShellRenderer final : public QObject
{
public:
    ShellRenderer(std::unique_ptr<FramebufferClient> client, const QUrl &qmlUrl,
                  QObject *parent = nullptr)
        : QObject(parent)
        , client_(std::move(client))
        , state_(new ShellState(this))
        , touchDevice_(new QPointingDevice(
              QStringLiteral("qdfr Touch Bar"), 1, QInputDevice::DeviceType::TouchScreen,
              QPointingDevice::PointerType::Finger, QInputDevice::Capability::Position, 16, 0,
              QStringLiteral("seat-touchbar"), QPointingDeviceUniqueId(), this))
    {
        QWindowSystemInterface::registerInputDevice(touchDevice_);
        renderControl_ = new QQuickRenderControl(this);
        window_ = new QQuickWindow(renderControl_);
        engine_ = new QQmlEngine(this);

        const Geometry &geometry = client_->geometry();
        window_->setGeometry(0, 0, int(geometry.width), int(geometry.height));
        window_->contentItem()->setSize(QSizeF(geometry.width, geometry.height));

        for (int index = 0; index < BufferCount; ++index) {
            images_[index] = QImage(client_->bufferData(index), int(geometry.width),
                                    int(geometry.height), qsizetype(geometry.stride),
                                    QImage::Format_RGB32);
            if (images_[index].isNull())
                throw std::runtime_error("Qt rejected an externally backed framebuffer image");
            images_[index].fill(Qt::black);
        }

        QQmlComponent component(engine_, qmlUrl);
        if (component.isError())
            throw std::runtime_error(component.errorString().toStdString());
        QVariantMap initialProperties;
        initialProperties.insert(QStringLiteral("shellState"),
                                 QVariant::fromValue(static_cast<QObject *>(state_)));
        QObject *object = component.createWithInitialProperties(initialProperties);
        if (!object)
            throw std::runtime_error(component.errorString().toStdString());
        rootItem_ = qobject_cast<QQuickItem *>(object);
        if (!rootItem_) {
            delete object;
            throw std::runtime_error("QML root object must be a QQuickItem");
        }
        QQmlEngine::setObjectOwnership(rootItem_, QQmlEngine::CppOwnership);
        rootItem_->setParent(window_->contentItem());
        rootItem_->setParentItem(window_->contentItem());
        rootItem_->setSize(QSizeF(geometry.width, geometry.height));

        connect(renderControl_, &QQuickRenderControl::renderRequested, this,
                [this] { requestRender(); });
        connect(renderControl_, &QQuickRenderControl::sceneChanged, this,
                [this] { requestRender(); });

        client_->releaseReceived = [this](const ReleaseEvent &release) {
            if (!release.presented) {
                qWarning().noquote() << "daemon rejected frame" << release.sequence;
                state_->setStatus(QStringLiteral("frame rejected"));
            }
            if (renderPending_)
                scheduleRender();
        };
        client_->touchReceived = [this](const TouchWireEvent &event) { handleTouch(event); };
        client_->connectionFailed = [this](const QString &message) {
            qCritical().noquote() << message;
            QCoreApplication::exit(1);
        };

        renderTimer_.setSingleShot(true);
        renderTimer_.setInterval(16);
        connect(&renderTimer_, &QTimer::timeout, this, [this] { renderNow(); });

        metricsTimer_.setInterval(2000);
        connect(&metricsTimer_, &QTimer::timeout, this, [this] {
            const quint64 rendered = frameCount_ - previousMetricFrames_;
            previousMetricFrames_ = frameCount_;
            state_->setStatus(QStringLiteral("direct mmap · %1 fps").arg(rendered / 2));
            qInfo().noquote() << "rendered" << rendered / 2
                              << "fps; active contacts" << contacts_.size();
        });
        metricsTimer_.start();

        qInfo().noquote() << "qdfr-shell prototype connected:" << geometry.width << "x"
                          << geometry.height << "stride" << geometry.stride;
        qInfo() << "Qt Quick software scenegraph renders directly into all three mmap buffers";
        requestRender();
    }

    ~ShellRenderer() override
    {
        renderControl_->invalidate();
        delete window_;
    }

private:
    struct ContactState {
        QPointF position;
        std::optional<float> pressure;
        std::optional<float> major;
        std::optional<float> minor;
        QEventPoint::State state = QEventPoint::State::Stationary;
        bool changed = false;
    };

    void requestRender()
    {
        renderPending_ = true;
        scheduleRender();
    }

    void scheduleRender()
    {
        if (!renderTimer_.isActive())
            renderTimer_.start();
    }

    void renderNow()
    {
        if (!renderPending_)
            return;
        const auto buffer = client_->acquireBuffer();
        if (!buffer)
            return;

        renderPending_ = false;
        window_->setRenderTarget(QQuickRenderTarget::fromPaintDevice(&images_[*buffer]));
        renderControl_->polishItems();
        renderControl_->sync();
        renderControl_->render();

        ++sequence_;
        ++frameCount_;
        state_->setFrames(frameCount_);
        client_->submit(*buffer, sequence_);
    }

    void handleTouch(const TouchWireEvent &event)
    {
        switch (event.kind) {
        case TouchDownKind:
            contacts_[event.slot] = ContactState{event.position, event.pressure, event.major,
                                                 event.minor, QEventPoint::State::Pressed, true};
            break;
        case TouchMotionKind: {
            const auto iterator = contacts_.find(event.slot);
            if (iterator != contacts_.end()) {
                iterator->second.position = event.position;
                iterator->second.pressure = event.pressure;
                iterator->second.major = event.major;
                iterator->second.minor = event.minor;
                iterator->second.state = QEventPoint::State::Updated;
                iterator->second.changed = true;
            }
            break;
        }
        case TouchUpKind: {
            const auto iterator = contacts_.find(event.slot);
            if (iterator != contacts_.end()) {
                iterator->second.state = QEventPoint::State::Released;
                iterator->second.changed = true;
            }
            break;
        }
        case TouchCancelKind:
            cancelPending_ = true;
            break;
        case TouchFrameKind:
            deliverTouchFrame(event.timestampUsec);
            break;
        default:
            break;
        }
    }

    void deliverTouchFrame(quint64 timestampUsec)
    {
        if (cancelPending_) {
            QWindowSystemInterface::handleTouchCancelEvent<
                QWindowSystemInterface::SynchronousDelivery>(window_, timestampUsec / 1000,
                                                              touchDevice_);
            contacts_.clear();
            cancelPending_ = false;
            state_->setActiveContacts(0);
            state_->setLastGesture(QStringLiteral("cancel"));
            requestRender();
            return;
        }

        QList<QWindowSystemInterface::TouchPoint> points;
        bool anyChanged = false;
        int activeAfterFrame = 0;
        points.reserve(qsizetype(contacts_.size()));
        for (const auto &[slot, contact] : contacts_) {
            const QEventPoint::State state = contact.changed ? contact.state
                                                             : QEventPoint::State::Stationary;
            QWindowSystemInterface::TouchPoint point;
            point.id = int(slot);
            point.state = state;
            point.pressure = contact.pressure.value_or(
                state == QEventPoint::State::Released ? 0.0F : 1.0F);
            const qreal major = contact.major.value_or(1.0F);
            const qreal minor = contact.minor.value_or(1.0F);
            point.area = QRectF(contact.position.x() - major / 2.0,
                                contact.position.y() - minor / 2.0, major, minor);
            points.append(point);
            anyChanged |= contact.changed;
            if (state != QEventPoint::State::Released)
                ++activeAfterFrame;
        }

        if (anyChanged)
            QWindowSystemInterface::handleTouchEvent<
                QWindowSystemInterface::SynchronousDelivery>(
                window_, timestampUsec / 1000, touchDevice_, points, Qt::NoModifier);

        for (auto iterator = contacts_.begin(); iterator != contacts_.end();) {
            if (iterator->second.state == QEventPoint::State::Released) {
                iterator = contacts_.erase(iterator);
            } else {
                iterator->second.state = QEventPoint::State::Stationary;
                iterator->second.changed = false;
                ++iterator;
            }
        }
        state_->setActiveContacts(activeAfterFrame);
        requestRender();
    }

    std::unique_ptr<FramebufferClient> client_;
    ShellState *state_ = nullptr;
    QPointingDevice *touchDevice_ = nullptr;
    QQuickRenderControl *renderControl_ = nullptr;
    QQuickWindow *window_ = nullptr;
    QQmlEngine *engine_ = nullptr;
    QQuickItem *rootItem_ = nullptr;
    std::array<QImage, BufferCount> images_;
    std::unordered_map<quint32, ContactState> contacts_;
    QTimer renderTimer_;
    QTimer metricsTimer_;
    quint64 sequence_ = 0;
    quint64 frameCount_ = 0;
    quint64 previousMetricFrames_ = 0;
    bool renderPending_ = false;
    bool cancelPending_ = false;
};

} // namespace

int main(int argc, char **argv)
{
    // Use offscreen platform for headless rendering
    qputenv("QT_QPA_PLATFORM", "offscreen");
    qputenv("QT_QPA_PLATFORMTHEME", QByteArray());
    qputenv("QT_QUICK_BACKEND", "software");
    QQuickWindow::setGraphicsApi(QSGRendererInterface::Software);
    
    // Force Qt logging to stdout
    qputenv("QT_LOGGING_RULES", "*.debug=true");
    
    QGuiApplication application(argc, argv);
    QCoreApplication::setApplicationName(QStringLiteral("qdfr-shell-prototype"));

    qInfo().noquote() << "qdfr-shell-prototype starting...";

    QCommandLineParser parser;
    parser.setApplicationDescription(
        QStringLiteral("Throwaway QQuickRenderControl prototype for qdfr"));
    parser.addHelpOption();
    QCommandLineOption socketOption(QStringList{QStringLiteral("s"), QStringLiteral("socket")},
                                    QStringLiteral("Framebuffer socket path"),
                                    QStringLiteral("path"));
    QCommandLineOption qmlOption(QStringList{QStringLiteral("q"), QStringLiteral("qml")},
                                 QStringLiteral("QML Item to render"), QStringLiteral("path"));
    parser.addOption(socketOption);
    parser.addOption(qmlOption);
    parser.process(application);

    QString socketPath = parser.value(socketOption);
    if (socketPath.isEmpty())
        socketPath = qEnvironmentVariable("QDFR_FRAMEBUFFER_SOCKET",
                                          QStringLiteral("/run/qdfr/framebuffer.sock"));

    QUrl qmlUrl(QStringLiteral("qrc:/qdfr-shell/Main.qml"));
    if (parser.isSet(qmlOption)) {
        const QFileInfo qmlFile(parser.value(qmlOption));
        qmlUrl = QUrl::fromLocalFile(qmlFile.absoluteFilePath());
    }

    try {
        auto client = std::make_unique<FramebufferClient>(socketPath);

        ShellRenderer renderer(std::move(client), qmlUrl);

        return application.exec();
    } catch (const std::exception &error) {
        qCritical().noquote() << "Exception:" << error.what();
        return 1;
    }
}

#include "main.moc"

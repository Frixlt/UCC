// SPDX-License-Identifier: GPL-3.0-or-later

#include "AsyncRead.hpp"
#include "DbusConstants.hpp"
#include "UccdClient.hpp"

#include <QtTest/QtTest>
#include <QCoreApplication>
#include <QDBusConnection>
#include <QDBusConnectionInterface>
#include <QDBusContext>
#include <QDBusError>
#include <QDBusMessage>
#include <QDBusVirtualObject>
#include <QMetaObject>
#include <QMutex>
#include <QMutexLocker>
#include <QPointer>
#include <QScopeGuard>
#include <QSignalSpy>
#include <QThread>
#include <QVariantMap>
#include <atomic>
#include <memory>

class MockUccdObject : public QObject, protected QDBusContext
{
  Q_OBJECT
  Q_CLASSINFO( "D-Bus Interface", "com.uniwill.uccd" )

public:
  explicit MockUccdObject( QObject *parent = nullptr )
    : QObject( parent )
  {
  }

  std::atomic< int > brightnessCalls{ 0 };
  std::atomic< int > modeButtonGetCalls{ 0 };
  std::atomic< int > fnLockCalls{ 0 };

  void setActiveProfileJson( const QString &json )
  {
    QMutexLocker lock( &m_mutex );
    m_activeProfileJson = json;
  }

  void setCpuPowerJson( const QString &json )
  {
    QMutexLocker lock( &m_mutex );
    m_cpuPowerJson = json;
  }

  void setFanTemp( const QVariant &data, qint64 timestamp )
  {
    QMutexLocker lock( &m_mutex );
    m_fanTempData = data;
    m_fanTempTimestamp = timestamp;
  }

  QString lastModeButtonCaller()
  {
    QMutexLocker lock( &m_mutex );
    return m_lastModeButtonCaller;
  }

public slots:
  QString GetModeButtonAction()
  {
    {
      QMutexLocker lock( &m_mutex );
      m_lastModeButtonCaller = message().service();
    }
    ++modeButtonGetCalls;
    return QStringLiteral( "cycle_profiles" );
  }

  QString GetDelayedModeButtonAction()
  {
    // Exceeds the historical 1500 ms read timeout (F-42) while staying well under 12000 ms.
    QThread::msleep( 1700 );
    return QStringLiteral( "delayed_ok" );
  }

  QString GetHotkeyActionsJSON()
  {
    return QStringLiteral( "{\"fn_f2\":\"lock_screen\"}" );
  }

  int GetWrongTypeString()
  {
    return 42;
  }

  int GetDisplayBrightness()
  {
    ++brightnessCalls;
    return 75;
  }

  bool SetDisplayBrightness( int brightness )
  {
    return brightness >= 0 && brightness <= 100;
  }

  bool SetModeButtonAction( const QString &action )
  {
    return action != QLatin1String( "reject" );
  }

  void SetFnLockStatus( bool enabled )
  {
    Q_UNUSED( enabled )
    ++fnLockCalls;
  }

  void SetMuxBootMode( const QString &mode )
  {
    Q_UNUSED( mode )
  }

  QString SetChargeType( const QString &type )
  {
    Q_UNUSED( type )
    return QStringLiteral( "not-a-bool" );
  }

  QString GetActiveProfileJSON()
  {
    QMutexLocker lock( &m_mutex );
    return m_activeProfileJson;
  }

  QString GetCpuPowerValuesJSON()
  {
    QMutexLocker lock( &m_mutex );
    return m_cpuPowerJson;
  }

  QVariantMap GetFanDataCPU()
  {
    QMutexLocker lock( &m_mutex );
    QVariantMap tempEntry;
    tempEntry.insert( QStringLiteral( "data" ), m_fanTempData );
    tempEntry.insert( QStringLiteral( "timestamp" ), m_fanTempTimestamp );
    QVariantMap outer;
    outer.insert( QStringLiteral( "temp" ), tempEntry );
    return outer;
  }

private:
  QMutex m_mutex;
  QString m_activeProfileJson = QStringLiteral( "{\"nvidiaCTGPOffset\":15}" );
  QString m_cpuPowerJson = QStringLiteral( "{\"powerDraw\":24.5}" );
  QVariant m_fanTempData = 52;
  qint64 m_fanTempTimestamp = 12345;
  QString m_lastModeButtonCaller;
};

class MockUccdServer
{
public:
  MockUccdServer() = default;
  ~MockUccdServer() { stop(); }

  bool start( const QString &serviceName = ucc::kDbusServiceLatin1 )
  {
    if ( m_running )
      return true;
    if ( !QDBusConnection::systemBus().isConnected() )
      return false;

    m_serviceName = serviceName;
    m_connName = QStringLiteral( "mock-uccd-server-%1" ).arg( ++s_counter );
    m_thread = std::make_unique< QThread >();
    m_thread->start();

    bool ok = false;
    QObject *dispatcher = new QObject();
    dispatcher->moveToThread( m_thread.get() );
    QMetaObject::invokeMethod(
      dispatcher,
      [this, dispatcher, &ok]() {
        auto conn = QDBusConnection::connectToBus( QDBusConnection::SystemBus, m_connName );
        if ( conn.isConnected() )
        {
          m_object = new MockUccdObject();
          const bool objOk = conn.registerObject(
            ucc::kDbusPathLatin1,
            m_object,
            QDBusConnection::ExportAllSlots );
          const bool svcOk = objOk && conn.registerService( m_serviceName );
          if ( svcOk )
          {
            ok = true;
          }
          else
          {
            conn.unregisterObject( ucc::kDbusPathLatin1 );
            delete m_object;
            m_object = nullptr;
            QDBusConnection::disconnectFromBus( m_connName );
          }
        }
        delete dispatcher;
      },
      Qt::BlockingQueuedConnection );

    if ( !ok )
    {
      m_thread->quit();
      m_thread->wait();
      m_thread.reset();
      return false;
    }

    m_running = true;
    return true;
  }

  void stop()
  {
    if ( !m_running )
      return;

    QMetaObject::invokeMethod(
      m_object,
      [this]() {
        QDBusConnection conn( m_connName );
        if ( conn.isConnected() )
        {
          conn.unregisterService( m_serviceName );
          conn.unregisterObject( ucc::kDbusPathLatin1 );
        }
        delete m_object;
        m_object = nullptr;
      },
      Qt::BlockingQueuedConnection );

    m_thread->quit();
    m_thread->wait();
    m_thread.reset();
    QDBusConnection::disconnectFromBus( m_connName );
    m_running = false;
  }

  MockUccdObject *object() const { return m_object; }

private:
  static inline int s_counter = 0;
  QString m_serviceName;
  QString m_connName;
  std::unique_ptr< QThread > m_thread;
  MockUccdObject *m_object = nullptr;
  bool m_running = false;
};

#define REQUIRE_ISOLATED_SYSTEM_BUS()                                                                \
  do                                                                                                 \
  {                                                                                                  \
    if ( !QDBusConnection::systemBus().isConnected() )                                               \
    {                                                                                                \
      const QString sysAddr = qEnvironmentVariable( "DBUS_SYSTEM_BUS_ADDRESS" );                     \
      const QString requireEnv = qEnvironmentVariable( "UCC_REQUIRE_DBUS_TESTS" );                   \
      const QString ciEnv = qEnvironmentVariable( "CI" ).trimmed();                                  \
      const QString ghaEnv = qEnvironmentVariable( "GITHUB_ACTIONS" ).trimmed();                     \
      const bool inCi = ( !ciEnv.isEmpty() && ciEnv != QLatin1String( "0" )                          \
                          && ciEnv.compare( QLatin1String( "false" ), Qt::CaseInsensitive ) != 0 )   \
                        || ( !ghaEnv.isEmpty() && ghaEnv != QLatin1String( "0" )                     \
                             && ghaEnv.compare( QLatin1String( "false" ), Qt::CaseInsensitive ) != 0 ); \
      if ( requireEnv == QLatin1String( "1" ) || !sysAddr.isEmpty() || inCi )                        \
      {                                                                                              \
        const QString err = QDBusConnection::systemBus().lastError().message();                      \
        QFAIL( qPrintable(                                                                           \
          QStringLiteral(                                                                            \
            "Isolated D-Bus system bus connection failed (DBUS_SYSTEM_BUS_ADDRESS='%1', "            \
            "UCC_REQUIRE_DBUS_TESTS='%2', CI='%3', GITHUB_ACTIONS='%4'): %5" )                       \
            .arg( sysAddr, requireEnv, ciEnv, ghaEnv, err ) ) );                                     \
      }                                                                                              \
      QSKIP( "Isolated D-Bus daemon is not available (local skip; set CI=1 or "                      \
             "UCC_REQUIRE_DBUS_TESTS=1 to fail)" );                                                  \
    }                                                                                                \
  } while ( false )

class TestLibUccDbusAsync : public QObject
{
  Q_OBJECT

private slots:
  void offlineDaemonHandlesNullContextAndCallbacks()
  {
    // On an isolated bus without uccd registered, client must start disconnected.
    ucc::UccdClient client;
    QVERIFY( !client.isConnected() );

    // Null context + empty callback must not crash.
    QCOMPARE( client.getModeButtonActionAsync( nullptr, {} ), nullptr );
    QCOMPARE( client.setModeButtonActionAsync( "firmware", nullptr, {} ), nullptr );
    QCOMPARE( client.getHotkeyActionsJsonAsync( nullptr, {} ), nullptr );
    QCOMPARE( client.setHotkeyActionAsync( "fn_f2", "lock_screen", nullptr, {} ), nullptr );
    client.setDisplayBrightnessAsync( 50, {}, nullptr );
    client.requestMonitoringSnapshot( false, {}, nullptr );

    // Null context + valid callback must report unavailable cleanly.
    bool getCalled = false;
    std::optional< std::string > getVal = std::string( "sentinel" );
    QString getErr;
    QCOMPARE(
      client.getModeButtonActionAsync(
        nullptr,
        [&]( const std::optional< std::string > &val, const QString &err ) {
          getCalled = true;
          getVal = val;
          getErr = err;
        } ),
      nullptr );
    QVERIFY( getCalled );
    QVERIFY( !getVal.has_value() );
    QVERIFY( !getErr.isEmpty() );

    bool setCalled = false;
    bool setOk = true;
    QString setErr;
    QCOMPARE(
      client.setModeButtonActionAsync(
        "cycle_profiles",
        nullptr,
        [&]( bool ok, const QString &err ) {
          setCalled = true;
          setOk = ok;
          setErr = err;
        } ),
      nullptr );
    QVERIFY( setCalled );
    QVERIFY( !setOk );
    QVERIFY( !setErr.isEmpty() );

    bool hotkeyGetCalled = false;
    std::optional< std::string > gotJson = std::string( "sentinel" );
    QString hotkeyGetErr;
    QCOMPARE(
      client.getHotkeyActionsJsonAsync(
        nullptr,
        [&]( const std::optional< std::string > &raw, const QString &err ) {
          hotkeyGetCalled = true;
          gotJson = raw;
          hotkeyGetErr = err;
        } ),
      nullptr );
    QVERIFY( hotkeyGetCalled );
    QVERIFY( !gotJson.has_value() );
    QVERIFY( !hotkeyGetErr.isEmpty() );

    bool brightCalled = false;
    bool brightOk = true;
    client.setDisplayBrightnessAsync(
      42,
      [&]( bool ok ) {
        brightCalled = true;
        brightOk = ok;
      },
      nullptr );
    QVERIFY( brightCalled );
    QVERIFY( !brightOk );
  }

  void asyncReadNullConsumerReceivesRealReplyOnIsolatedBus()
  {
    REQUIRE_ISOLATED_SYSTEM_BUS();

    MockUccdServer server;
    QVERIFY( server.start() );

    bool called = false;
    std::optional< QVariant > received;
    ucc::readUccdAsync(
      nullptr,
      QStringLiteral( "GetModeButtonAction" ),
      {},
      [&]( std::optional< QVariant > val ) {
        called = true;
        received = std::move( val );
      } );

    QTRY_VERIFY_WITH_TIMEOUT( called, 3000 );
    QVERIFY( received.has_value() );
    QCOMPARE( received->toString(), QStringLiteral( "cycle_profiles" ) );
    QCOMPARE( server.object()->modeButtonGetCalls.load(), 1 );
  }

  void asyncReadEmptyCallbackDispatchesWithoutThrowing()
  {
    REQUIRE_ISOLATED_SYSTEM_BUS();

    MockUccdServer server;
    QVERIFY( server.start() );

    QObject consumer;
    ucc::readUccdAsync( nullptr, QStringLiteral( "GetDisplayBrightness" ), {}, {} );
    ucc::readUccdAsync( &consumer, QStringLiteral( "GetDisplayBrightness" ), {}, {} );
    ucc::readUccdBatch( nullptr, {}, {} );
    ucc::readUccdBatch( &consumer, {}, {} );
    ucc::readUccdBatch( nullptr, { QStringLiteral( "GetDisplayBrightness" ) }, {} );

    QTRY_COMPARE_WITH_TIMEOUT( server.object()->brightnessCalls.load(), 3, 3000 );
  }

  void asyncReadDestroyedConsumerDiscardsRealReply()
  {
    REQUIRE_ISOLATED_SYSTEM_BUS();

    MockUccdServer server;
    QVERIFY( server.start() );

    bool called = false;
    {
      auto consumer = std::make_unique< QObject >();
      ucc::readUccdAsync(
        consumer.get(),
        QStringLiteral( "GetDisplayBrightness" ),
        {},
        [&]( std::optional< QVariant > ) { called = true; } );
    }

    QTRY_COMPARE_WITH_TIMEOUT( server.object()->brightnessCalls.load(), 1, 3000 );

    // Issue a second RPC on a live consumer over the same D-Bus connection so the
    // event loop deterministically processes delivery of the first reply before checking `!called`.
    QObject probeConsumer;
    bool probeDone = false;
    std::optional< QVariant > probeVal;
    ucc::readUccdAsync(
      &probeConsumer,
      QStringLiteral( "GetDisplayBrightness" ),
      {},
      [&]( std::optional< QVariant > val ) {
        probeDone = true;
        probeVal = std::move( val );
      } );
    QTRY_VERIFY_WITH_TIMEOUT( probeDone, 3000 );
    QCOMPARE( server.object()->brightnessCalls.load(), 2 );
    QVERIFY( probeVal.has_value() );
    QCOMPARE( probeVal->toInt(), 75 );
    QCoreApplication::processEvents();
    QVERIFY( !called );
  }

  void asyncBatchNullConsumerReturnsAllMockValues()
  {
    REQUIRE_ISOLATED_SYSTEM_BUS();

    MockUccdServer server;
    QVERIFY( server.start() );

    bool called = false;
    QVariantMap result;
    ucc::readUccdBatch(
      nullptr,
      { QStringLiteral( "GetDisplayBrightness" ), QStringLiteral( "GetModeButtonAction" ) },
      [&]( const QVariantMap &values ) {
        called = true;
        result = values;
      } );

    QTRY_VERIFY_WITH_TIMEOUT( called, 3000 );
    QCOMPARE( result.value( QStringLiteral( "GetDisplayBrightness" ) ).toInt(), 75 );
    QCOMPARE( result.value( QStringLiteral( "GetModeButtonAction" ) ).toString(), QStringLiteral( "cycle_profiles" ) );
  }

  void lazyConnectToDaemonEmitsConnectionStatusChanged()
  {
    REQUIRE_ISOLATED_SYSTEM_BUS();

    ucc::UccdClient client;
    QVERIFY( !client.isConnected() );

    QSignalSpy spy( &client, &ucc::UccdClient::connectionStatusChanged );

    MockUccdServer server;
    QVERIFY( server.start() );

    // Invoke before spinning the event loop so lazy connectToDaemon() performs
    // the disconnected -> connected transition.
    bool called = false;
    std::optional< std::string > value;
    QString error;
    QPointer< QDBusPendingCallWatcher > watcher = client.getModeButtonActionAsync(
      nullptr,
      [&]( const std::optional< std::string > &val, const QString &err ) {
        called = true;
        value = val;
        error = err;
      } );
    QVERIFY( watcher != nullptr );
    QVERIFY( client.isConnected() );
    QVERIFY( spy.count() >= 1 );
    QCOMPARE( spy.first().at( 0 ).toBool(), true );

    QTRY_VERIFY_WITH_TIMEOUT( called, 3000 );
    QVERIFY( error.isEmpty() );
    QCOMPARE( value, std::optional< std::string >( "cycle_profiles" ) );
    QTRY_VERIFY_WITH_TIMEOUT( watcher.isNull(), 3000 );
  }

  void callBoolAsyncEnforcesAllowEmptyReplyAndTypeChecking()
  {
    REQUIRE_ISOLATED_SYSTEM_BUS();

    MockUccdServer server;
    QVERIFY( server.start() );

    ucc::UccdClient client;
    QVERIFY( client.isConnected() );

    // SetFnLockStatus returns void (empty reply) and opts into allowEmptyReply = true.
    bool fnDone = false;
    bool fnOk = false;
    QString fnErr = QStringLiteral( "sentinel" );
    QVERIFY(
      client.setFnLockAsync(
        true,
        nullptr,
        [&]( bool ok, const QString &err ) {
          fnDone = true;
          fnOk = ok;
          fnErr = err;
        } ) != nullptr );
    QTRY_VERIFY_WITH_TIMEOUT( fnDone, 3000 );
    QVERIFY( fnOk );
    QVERIFY( fnErr.isEmpty() );
    QCOMPARE( server.object()->fnLockCalls.load(), 1 );

    // Other bool methods returning an empty reply must fail with false.
    bool emptyDone = false;
    bool emptyOk = true;
    QString emptyErr;
    QVERIFY(
      client.setMuxBootModeAsync(
        "dgpu",
        nullptr,
        [&]( bool ok, const QString &err ) {
          emptyDone = true;
          emptyOk = ok;
          emptyErr = err;
        } ) != nullptr );
    QTRY_VERIFY_WITH_TIMEOUT( emptyDone, 3000 );
    QVERIFY( !emptyOk );
    QVERIFY( !emptyErr.isEmpty() );

    // Non-boolean reply must fail with false.
    bool typeDone = false;
    bool typeOk = true;
    QString typeErr;
    QVERIFY(
      client.setChargeTypeAsync(
        "Standard",
        nullptr,
        [&]( bool ok, const QString &err ) {
          typeDone = true;
          typeOk = ok;
          typeErr = err;
        } ) != nullptr );
    QTRY_VERIFY_WITH_TIMEOUT( typeDone, 3000 );
    QVERIFY( !typeOk );
    QVERIFY( !typeErr.isEmpty() );
  }

  void callStringAsyncValidatesTypeAndErrors()
  {
    REQUIRE_ISOLATED_SYSTEM_BUS();

    MockUccdServer server;
    QVERIFY( server.start() );

    ucc::UccdClient client;
    QVERIFY( client.isConnected() );

    // Valid JSON string reply
    bool jsonDone = false;
    std::optional< std::string > jsonVal;
    QString jsonErr;
    QVERIFY(
      client.getHotkeyActionsJsonAsync(
        nullptr,
        [&]( const std::optional< std::string > &val, const QString &err ) {
          jsonDone = true;
          jsonVal = val;
          jsonErr = err;
        } ) != nullptr );
    QTRY_VERIFY_WITH_TIMEOUT( jsonDone, 3000 );
    QVERIFY( jsonErr.isEmpty() );
    QCOMPARE( jsonVal, std::optional< std::string >( "{\"fn_f2\":\"lock_screen\"}" ) );

    // Non-string reply must return std::nullopt with an error message.
    bool wrongTypeDone = false;
    std::optional< std::string > wrongTypeVal = std::string( "sentinel" );
    QString wrongTypeErr;
    QVERIFY(
      client.callStringAsync(
        QStringLiteral( "GetWrongTypeString" ),
        {},
        nullptr,
        [&]( const std::optional< std::string > &val, const QString &err ) {
          wrongTypeDone = true;
          wrongTypeVal = val;
          wrongTypeErr = err;
        } ) != nullptr );
    QTRY_VERIFY_WITH_TIMEOUT( wrongTypeDone, 3000 );
    QVERIFY( !wrongTypeVal.has_value() );
    QVERIFY( !wrongTypeErr.isEmpty() );
  }

  void numericParsersRejectNullAndNonNumericValues()
  {
    REQUIRE_ISOLATED_SYSTEM_BUS();

    MockUccdServer server;
    QVERIFY( server.start() );

    ucc::UccdClient client;
    QVERIFY( client.isConnected() );

    // Valid values
    QCOMPARE( client.getNVIDIAPowerOffset(), std::optional< int >( 15 ) );
    QVERIFY( client.getCpuPower().has_value() );
    QCOMPARE( *client.getCpuPower(), 24.5 );
    QCOMPARE( client.getCpuTemperature(), std::optional< int >( 52 ) );

    // Null / non-numeric values must return std::nullopt instead of 0 / 0.0
    server.object()->setActiveProfileJson( QStringLiteral( "{\"nvidiaCTGPOffset\":null}" ) );
    QCOMPARE( client.getNVIDIAPowerOffset(), std::nullopt );

    server.object()->setActiveProfileJson( QStringLiteral( "{\"nvidiaCTGPOffset\":\"invalid\"}" ) );
    QCOMPARE( client.getNVIDIAPowerOffset(), std::nullopt );

    server.object()->setCpuPowerJson( QStringLiteral( "{\"powerDraw\":null}" ) );
    QCOMPARE( client.getCpuPower(), std::nullopt );

    server.object()->setCpuPowerJson( QStringLiteral( "{\"powerDraw\":\"n/a\"}" ) );
    QCOMPARE( client.getCpuPower(), std::nullopt );

    server.object()->setFanTemp( QStringLiteral( "not-a-number" ), 12345 );
    QCOMPARE( client.getCpuTemperature(), std::nullopt );

    server.object()->setFanTemp( QVariant( false ), 12345 );
    QCOMPARE( client.getCpuTemperature(), std::nullopt );
  }

  void delayedReadExceedingOldTimeoutSucceeds()
  {
    REQUIRE_ISOLATED_SYSTEM_BUS();

    MockUccdServer server;
    QVERIFY( server.start() );

    ucc::UccdClient client;
    QVERIFY( client.isConnected() );

    bool done = false;
    std::optional< std::string > val;
    QString err;
    QVERIFY(
      client.callStringAsync(
        QStringLiteral( "GetDelayedModeButtonAction" ),
        {},
        nullptr,
        [&]( const std::optional< std::string > &v, const QString &e ) {
          done = true;
          val = v;
          err = e;
        } ) != nullptr );

    QTRY_VERIFY_WITH_TIMEOUT( done, 5000 );
    QVERIFY2( err.isEmpty(), qPrintable( err ) );
    QCOMPARE( val, std::optional< std::string >( "delayed_ok" ) );
  }

  void envServiceOverrideConnectsToCustomService()
  {
    REQUIRE_ISOLATED_SYSTEM_BUS();

    const QByteArray prevService = qgetenv( "UCCD_DBUS_SERVICE" );
    const QByteArray prevSession = qgetenv( "UCCD_DBUS_SESSION" );
    const bool hadService = qEnvironmentVariableIsSet( "UCCD_DBUS_SERVICE" );
    const bool hadSession = qEnvironmentVariableIsSet( "UCCD_DBUS_SESSION" );
    const auto restoreEnv = qScopeGuard( [&]() {
      if ( hadService )
        qputenv( "UCCD_DBUS_SERVICE", prevService );
      else
        qunsetenv( "UCCD_DBUS_SERVICE" );
      if ( hadSession )
        qputenv( "UCCD_DBUS_SESSION", prevSession );
      else
        qunsetenv( "UCCD_DBUS_SESSION" );
    } );

    const QString customService = QStringLiteral( "org.test.uccd.custom_f42" );
    MockUccdServer server;
    QVERIFY( server.start( customService ) );

    qputenv( "UCCD_DBUS_SERVICE", customService.toUtf8() );
    qputenv( "UCCD_DBUS_SESSION", "0" );

    ucc::UccdClient client;
    QVERIFY( client.isConnected() );

    bool done = false;
    std::optional< std::string > val;
    QString err;
    QVERIFY(
      client.getModeButtonActionAsync(
        nullptr,
        [&]( const std::optional< std::string > &v, const QString &e ) {
          done = true;
          val = v;
          err = e;
        } ) != nullptr );

    QTRY_VERIFY_WITH_TIMEOUT( done, 3000 );
    QVERIFY2( err.isEmpty(), qPrintable( err ) );
    QCOMPARE( val, std::optional< std::string >( "cycle_profiles" ) );
  }

  void asyncReadDelayedReplyExceedingOldTimeoutSucceeds()
  {
    REQUIRE_ISOLATED_SYSTEM_BUS();

    MockUccdServer server;
    QVERIFY( server.start() );

    QObject consumer;
    bool done = false;
    std::optional< QVariant > val;
    ucc::readUccdAsync(
      &consumer,
      QStringLiteral( "GetDelayedModeButtonAction" ),
      {},
      [&]( std::optional< QVariant > v ) {
        done = true;
        val = std::move( v );
      } );

    QTRY_VERIFY_WITH_TIMEOUT( done, 5000 );
    QVERIFY( val.has_value() );
    QCOMPARE( val->toString(), QStringLiteral( "delayed_ok" ) );
  }

  void asyncReadHonorsEnvServiceAndSessionOverrides()
  {
    REQUIRE_ISOLATED_SYSTEM_BUS();

    const QByteArray prevService = qgetenv( "UCCD_DBUS_SERVICE" );
    const QByteArray prevSession = qgetenv( "UCCD_DBUS_SESSION" );
    const bool hadService = qEnvironmentVariableIsSet( "UCCD_DBUS_SERVICE" );
    const bool hadSession = qEnvironmentVariableIsSet( "UCCD_DBUS_SESSION" );
    const auto restoreEnv = qScopeGuard( [&]() {
      if ( hadService )
        qputenv( "UCCD_DBUS_SERVICE", prevService );
      else
        qunsetenv( "UCCD_DBUS_SERVICE" );
      if ( hadSession )
        qputenv( "UCCD_DBUS_SESSION", prevSession );
      else
        qunsetenv( "UCCD_DBUS_SESSION" );
    } );

    const QString customService = QStringLiteral( "org.test.uccd.custom_async_read" );
    MockUccdServer server;
    QVERIFY( server.start( customService ) );

    qputenv( "UCCD_DBUS_SERVICE", customService.toUtf8() );
    qputenv( "UCCD_DBUS_SESSION", "0" );

    const ucc::ResolvedDbusTarget sysTarget = ucc::resolveDbusTarget();
    QCOMPARE( sysTarget.serviceName, customService );
    QVERIFY( !sysTarget.useSession );

    QObject consumer;
    bool sysDone = false;
    std::optional< QVariant > sysVal;
    ucc::readUccdAsync(
      &consumer,
      QStringLiteral( "GetModeButtonAction" ),
      {},
      [&]( std::optional< QVariant > v ) {
        sysDone = true;
        sysVal = std::move( v );
      } );

    QTRY_VERIFY_WITH_TIMEOUT( sysDone, 3000 );
    QVERIFY( sysVal.has_value() );
    QCOMPARE( sysVal->toString(), QStringLiteral( "cycle_profiles" ) );
    QCOMPARE( server.object()->modeButtonGetCalls.load(), 1 );
    const QString sysBaseService = QDBusConnection::systemBus().baseService();
    QVERIFY( !sysBaseService.isEmpty() );
    QCOMPARE( server.object()->lastModeButtonCaller(), sysBaseService );

    // Switching UCCD_DBUS_SESSION=1 must resolve to the session bus and run readUccdAsync
    // unconditionally (even when CTest aliases DBUS_SESSION_BUS_ADDRESS == DBUS_SYSTEM_BUS_ADDRESS).
    qputenv( "UCCD_DBUS_SESSION", "1" );
    const ucc::ResolvedDbusTarget sessTarget = ucc::resolveDbusTarget();
    QCOMPARE( sessTarget.serviceName, customService );
    QVERIFY( sessTarget.useSession );

    bool sessDone = false;
    std::optional< QVariant > sessVal = QVariant( QStringLiteral( "sentinel" ) );
    ucc::readUccdAsync(
      &consumer,
      QStringLiteral( "GetModeButtonAction" ),
      {},
      [&]( std::optional< QVariant > v ) {
        sessDone = true;
        sessVal = std::move( v );
      } );
    QTRY_VERIFY_WITH_TIMEOUT( sessDone, 3000 );

    const bool sharedSessionAndSystemBus =
      !qEnvironmentVariable( "DBUS_SESSION_BUS_ADDRESS" ).isEmpty()
      && qEnvironmentVariable( "DBUS_SESSION_BUS_ADDRESS" )
           == qEnvironmentVariable( "DBUS_SYSTEM_BUS_ADDRESS" );
    if ( sharedSessionAndSystemBus )
    {
      QVERIFY( sessVal.has_value() );
      QCOMPARE( sessVal->toString(), QStringLiteral( "cycle_profiles" ) );
      QCOMPARE( server.object()->modeButtonGetCalls.load(), 2 );
      const QString sessBaseService = QDBusConnection::sessionBus().baseService();
      QVERIFY( !sessBaseService.isEmpty() );
      QVERIFY( sysBaseService != sessBaseService );
      QCOMPARE( server.object()->lastModeButtonCaller(), sessBaseService );
    }
    else
    {
      QVERIFY( !sessVal.has_value() );
      QCOMPARE( server.object()->modeButtonGetCalls.load(), 1 );
      QCOMPARE( server.object()->lastModeButtonCaller(), sysBaseService );
    }
  }

  void asyncCallsDoNotTriggerIntrospect()
  {
    REQUIRE_ISOLATED_SYSTEM_BUS();

    class IntrospectSpyObject : public QDBusVirtualObject
    {
    public:
      mutable std::atomic< int > introspectCalls{ 0 };
      std::atomic< int > getCalls{ 0 };
      std::atomic< int > setCalls{ 0 };

      QString introspect( const QString & ) const override
      {
        ++introspectCalls;
        return QStringLiteral(
          "<interface name=\"com.uniwill.uccd\">"
          "<method name=\"IsDeviceSupported\"><arg type=\"b\" direction=\"out\"/></method>"
          "<method name=\"GetModeButtonAction\"><arg type=\"s\" direction=\"out\"/></method>"
          "<method name=\"SetModeButtonAction\">"
          "<arg type=\"s\" direction=\"in\"/>"
          "<arg type=\"b\" direction=\"out\"/>"
          "</method>"
          "</interface>" );
      }

      bool handleMessage( const QDBusMessage &msg, const QDBusConnection &bus ) override
      {
        const QString member = msg.member();
        if ( member == QLatin1String( "GetModeButtonAction" ) )
        {
          ++getCalls;
          bus.send( msg.createReply( QStringLiteral( "cycle_profiles" ) ) );
          return true;
        }
        if ( member == QLatin1String( "SetModeButtonAction" ) )
        {
          ++setCalls;
          bus.send( msg.createReply( true ) );
          return true;
        }
        if ( member == QLatin1String( "IsDeviceSupported" ) )
        {
          bus.send( msg.createReply( true ) );
          return true;
        }
        return false;
      }
    };

    const QByteArray prevService = qgetenv( "UCCD_DBUS_SERVICE" );
    const QByteArray prevSession = qgetenv( "UCCD_DBUS_SESSION" );
    const bool hadService = qEnvironmentVariableIsSet( "UCCD_DBUS_SERVICE" );
    const bool hadSession = qEnvironmentVariableIsSet( "UCCD_DBUS_SESSION" );
    const auto restoreEnv = qScopeGuard( [&]() {
      if ( hadService )
        qputenv( "UCCD_DBUS_SERVICE", prevService );
      else
        qunsetenv( "UCCD_DBUS_SERVICE" );
      if ( hadSession )
        qputenv( "UCCD_DBUS_SESSION", prevSession );
      else
        qunsetenv( "UCCD_DBUS_SESSION" );
    } );

    const QString spyService = QStringLiteral( "org.test.uccd.no_introspect_r7_4" );
    const QString connName = QStringLiteral( "mock-uccd-nointrospect" );
    auto thread = std::make_unique< QThread >();
    thread->start();

    IntrospectSpyObject *spyObj = nullptr;
    bool started = false;
    QObject *dispatcher = new QObject();
    dispatcher->moveToThread( thread.get() );
    QMetaObject::invokeMethod(
      dispatcher,
      [&]() {
        auto conn = QDBusConnection::connectToBus( QDBusConnection::SystemBus, connName );
        if ( conn.isConnected() )
        {
          spyObj = new IntrospectSpyObject();
          const bool objOk = conn.registerVirtualObject( ucc::kDbusPathLatin1, spyObj );
          const bool svcOk = objOk && conn.registerService( spyService );
          if ( svcOk )
          {
            started = true;
          }
          else
          {
            conn.unregisterObject( ucc::kDbusPathLatin1 );
            delete spyObj;
            spyObj = nullptr;
            QDBusConnection::disconnectFromBus( connName );
          }
        }
        delete dispatcher;
      },
      Qt::BlockingQueuedConnection );

    const auto stopSpy = qScopeGuard( [&]() {
      if ( spyObj )
      {
        QMetaObject::invokeMethod(
          spyObj,
          [&]() {
            QDBusConnection conn( connName );
            if ( conn.isConnected() )
            {
              conn.unregisterService( spyService );
              conn.unregisterObject( ucc::kDbusPathLatin1 );
            }
            delete spyObj;
            spyObj = nullptr;
          },
          Qt::BlockingQueuedConnection );
        QDBusConnection::disconnectFromBus( connName );
      }
      thread->quit();
      thread->wait();
    } );

    QVERIFY( started );

    qputenv( "UCCD_DBUS_SERVICE", spyService.toUtf8() );
    qputenv( "UCCD_DBUS_SESSION", "0" );

    // Constructing UccdClient (connectToDaemon) must NOT perform synchronous Introspect.
    ucc::UccdClient client;
    QVERIFY( client.isConnected() );
    QCOMPARE( spyObj->introspectCalls.load(), 0 );

    // Async string and bool calls must dispatch via QDBusMessage without QDBusInterface/Introspect.
    bool getDone = false;
    std::optional< std::string > getVal;
    QString getErr;
    QVERIFY(
      client.getModeButtonActionAsync(
        nullptr,
        [&]( const std::optional< std::string > &v, const QString &e ) {
          getDone = true;
          getVal = v;
          getErr = e;
        } ) != nullptr );
    QTRY_VERIFY_WITH_TIMEOUT( getDone, 3000 );
    QVERIFY2( getErr.isEmpty(), qPrintable( getErr ) );
    QCOMPARE( getVal, std::optional< std::string >( "cycle_profiles" ) );

    bool setDone = false;
    bool setOk = false;
    QString setErr;
    QVERIFY(
      client.setModeButtonActionAsync(
        "cycle_profiles",
        nullptr,
        [&]( bool ok, const QString &e ) {
          setDone = true;
          setOk = ok;
          setErr = e;
        } ) != nullptr );
    QTRY_VERIFY_WITH_TIMEOUT( setDone, 3000 );
    QVERIFY2( setErr.isEmpty(), qPrintable( setErr ) );
    QVERIFY( setOk );

    QCOMPARE( spyObj->getCalls.load(), 1 );
    QCOMPARE( spyObj->setCalls.load(), 1 );
    QCOMPARE( spyObj->introspectCalls.load(), 0 );

    // Synchronous call still works by lazily creating QDBusInterface on demand.
    QCOMPARE( client.isDeviceSupported(), std::optional< bool >( true ) );
  }

  void lightbarPowerLimitMethodTimeoutAndStrictIntReply()
  {
    // Zone 5 P2: SetLightbarPowerLimitPercent is Polkit-gated and must get 45s timeout,
    // while GetLightbarPowerLimitPercent is a Read getter with 12s timeout.
    QCOMPARE( ucc::methodTimeoutMs( QStringLiteral( "SetLightbarPowerLimitPercent" ) ), 45000 );
    QCOMPARE( ucc::methodTimeoutMs( QStringLiteral( "GetLightbarPowerLimitPercent" ) ), 12000 );

    // Zone 5 P3: Exercise UccdClient::getLightbarPowerLimitPercentAsync() end-to-end over D-Bus
    // with bool, string, and int replies to prove non-int replies are rejected (no implicit coercion).
    class LightbarReplyObject : public QDBusVirtualObject
    {
    public:
      std::atomic< int > mode{ 0 }; // 0=bool(true), 1=string("42"), 2=int(39), 3=int(0), 4=int(101)

      QString introspect( const QString & ) const override
      {
        return QStringLiteral(
          "<interface name=\"com.uniwill.uccd\">"
          "<method name=\"GetLightbarPowerLimitPercent\"><arg type=\"i\" direction=\"out\"/></method>"
          "</interface>" );
      }

      bool handleMessage( const QDBusMessage &msg, const QDBusConnection &bus ) override
      {
        if ( msg.member() == QLatin1String( "GetLightbarPowerLimitPercent" ) )
        {
          const int m = mode.load();
          if ( m == 0 )
            bus.send( msg.createReply( true ) );
          else if ( m == 1 )
            bus.send( msg.createReply( QStringLiteral( "42" ) ) );
          else if ( m == 2 )
            bus.send( msg.createReply( 39 ) );
          else if ( m == 3 )
            bus.send( msg.createReply( 0 ) );
          else
            bus.send( msg.createReply( 101 ) );
          return true;
        }
        return false;
      }
    };

    const QByteArray prevService = qgetenv( "UCCD_DBUS_SERVICE" );
    const QByteArray prevSession = qgetenv( "UCCD_DBUS_SESSION" );
    const bool hadService = qEnvironmentVariableIsSet( "UCCD_DBUS_SERVICE" );
    const bool hadSession = qEnvironmentVariableIsSet( "UCCD_DBUS_SESSION" );
    const auto restoreEnv = qScopeGuard( [&]() {
      if ( hadService )
        qputenv( "UCCD_DBUS_SERVICE", prevService );
      else
        qunsetenv( "UCCD_DBUS_SERVICE" );
      if ( hadSession )
        qputenv( "UCCD_DBUS_SESSION", prevSession );
      else
        qunsetenv( "UCCD_DBUS_SESSION" );
    } );

    const QString svcName = QStringLiteral( "org.test.uccd.lightbar_strict_int" );
    const QString connName = QStringLiteral( "mock-uccd-lightbar-strict-int" );
    auto thread = std::make_unique< QThread >();
    thread->start();

    LightbarReplyObject *mockObj = nullptr;
    bool started = false;
    QObject *dispatcher = new QObject();
    dispatcher->moveToThread( thread.get() );
    QMetaObject::invokeMethod(
      dispatcher,
      [&]() {
        auto conn = QDBusConnection::connectToBus( QDBusConnection::SessionBus, connName );
        if ( conn.isConnected() )
        {
          mockObj = new LightbarReplyObject();
          const bool objOk = conn.registerVirtualObject( ucc::kDbusPathLatin1, mockObj );
          const bool svcOk = objOk && conn.registerService( svcName );
          if ( svcOk )
            started = true;
          else
          {
            conn.unregisterObject( ucc::kDbusPathLatin1 );
            delete mockObj;
            mockObj = nullptr;
            QDBusConnection::disconnectFromBus( connName );
          }
        }
        delete dispatcher;
      },
      Qt::BlockingQueuedConnection );

    const auto stopMock = qScopeGuard( [&]() {
      if ( mockObj )
      {
        QMetaObject::invokeMethod(
          mockObj,
          [&]() {
            QDBusConnection conn( connName );
            if ( conn.isConnected() )
            {
              conn.unregisterService( svcName );
              conn.unregisterObject( ucc::kDbusPathLatin1 );
            }
            delete mockObj;
            mockObj = nullptr;
          },
          Qt::BlockingQueuedConnection );
        QDBusConnection::disconnectFromBus( connName );
      }
      thread->quit();
      thread->wait();
    } );

    QVERIFY( started );
    qputenv( "UCCD_DBUS_SERVICE", svcName.toUtf8() );
    qputenv( "UCCD_DBUS_SESSION", "1" );

    ucc::UccdClient client;
    QVERIFY( client.isConnected() );

    auto invokeGet = [&]( int replyMode, std::optional< int > &outVal, QString &outErr ) {
      mockObj->mode.store( replyMode );
      bool done = false;
      outVal.reset();
      outErr.clear();
      QVERIFY(
        client.getLightbarPowerLimitPercentAsync(
          nullptr,
          [&]( const std::optional< int > &v, const QString &e ) {
            done = true;
            outVal = v;
            outErr = e;
          } ) != nullptr );
      QTRY_VERIFY_WITH_TIMEOUT( done, 3000 );
    };

    // bool(true) must NOT coerce to 1
    std::optional< int > boolVal;
    QString boolErr;
    invokeGet( 0, boolVal, boolErr );
    QVERIFY( !boolVal.has_value() );
    QVERIFY( boolErr.contains( QStringLiteral( "Unexpected non-integer reply" ) ) );

    // QString("42") must NOT coerce to 42
    std::optional< int > strVal;
    QString strErr;
    invokeGet( 1, strVal, strErr );
    QVERIFY( !strVal.has_value() );
    QVERIFY( strErr.contains( QStringLiteral( "Unexpected non-integer reply" ) ) );

    // int(39) must succeed
    std::optional< int > intVal;
    QString intErr;
    invokeGet( 2, intVal, intErr );
    QVERIFY2( intErr.isEmpty(), qPrintable( intErr ) );
    QCOMPARE( intVal, std::optional< int >( 39 ) );

    // sentinel 0 (auth/offload failure) must be rejected as std::nullopt
    std::optional< int > zeroVal;
    QString zeroErr;
    invokeGet( 3, zeroVal, zeroErr );
    QVERIFY( !zeroVal.has_value() );
    QVERIFY( zeroErr.contains( QStringLiteral( "unavailable or out of range" ) ) );

    // out-of-range 101 must be rejected as std::nullopt
    std::optional< int > overVal;
    QString overErr;
    invokeGet( 4, overVal, overErr );
    QVERIFY( !overVal.has_value() );
    QVERIFY( overErr.contains( QStringLiteral( "unavailable or out of range" ) ) );
  }
};

QTEST_GUILESS_MAIN( TestLibUccDbusAsync )
#include "test_async_dbus.moc"

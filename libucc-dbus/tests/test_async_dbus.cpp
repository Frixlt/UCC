// SPDX-License-Identifier: GPL-3.0-or-later

#include "AsyncRead.hpp"
#include "UccdClient.hpp"

#include <QtTest/QtTest>
#include <QCoreApplication>
#include <QPointer>
#include <QSignalSpy>
#include <memory>

class TestLibUccDbusAsync : public QObject
{
  Q_OBJECT

private slots:
  void asyncReadNullConsumerInvokesCallbackAndCleansUpWatcher()
  {
    // Regression test: previously QObject::connect(..., consumer, ...) with
    // consumer == nullptr failed silently, never invoking ready() and leaking
    // the QDBusPendingCallWatcher.
    bool called = false;
    bool gotValue = true;
    ucc::readUccdAsync(
      nullptr,
      QStringLiteral( "GetModeButtonAction" ),
      {},
      [&]( std::optional< QVariant > val ) {
        called = true;
        gotValue = val.has_value();
      } );

    QTRY_VERIFY_WITH_TIMEOUT( called, 3000 );
    QVERIFY( !gotValue );
  }

  void asyncReadEmptyCallbackDoesNotThrow()
  {
    // Regression test: passing an empty std::function with consumer == nullptr
    // or a valid consumer must not throw std::bad_function_call.
    QObject consumer;
    ucc::readUccdAsync( nullptr, QStringLiteral( "GetDisplayBrightness" ), {}, {} );
    ucc::readUccdAsync( &consumer, QStringLiteral( "GetDisplayBrightness" ), {}, {} );
    ucc::readUccdBatch( nullptr, {}, {} );
    ucc::readUccdBatch( &consumer, {}, {} );
    ucc::readUccdBatch( nullptr, { QStringLiteral( "GetDisplayBrightness" ) }, {} );
    QTest::qWait( 100 );
    QVERIFY( true );
  }

  void asyncReadDestroyedConsumerDiscardsReply()
  {
    bool called = false;
    {
      auto consumer = std::make_unique< QObject >();
      ucc::readUccdAsync(
        consumer.get(),
        QStringLiteral( "GetDisplayBrightness" ),
        {},
        [&]( std::optional< QVariant > ) { called = true; } );
    }
    QTest::qWait( 150 );
    QVERIFY( !called );
  }

  void asyncBatchNullConsumerCompletes()
  {
    bool called = false;
    ucc::readUccdBatch(
      nullptr,
      { QStringLiteral( "GetDisplayBrightness" ), QStringLiteral( "GetModeButtonAction" ) },
      [&]( const QVariantMap & ) { called = true; } );
    QTRY_VERIFY_WITH_TIMEOUT( called, 3000 );
  }

  void modeButtonActionAsyncHandlesUnavailableDaemonAndNullContext()
  {
    ucc::UccdClient client;
    if ( client.isConnected() )
      QSKIP( "uccd daemon is running on system bus; offline fallback test skipped" );

    // Null context + empty callback must not crash.
    QCOMPARE( client.getModeButtonActionAsync( nullptr, {} ), nullptr );
    QCOMPARE( client.setModeButtonActionAsync( "firmware", nullptr, {} ), nullptr );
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

  void hotkeyActionsAsyncHandlesUnavailableDaemonAndNullContext()
  {
    ucc::UccdClient client;
    if ( client.isConnected() )
      QSKIP( "System uccd daemon is running; disconnected contract test skipped" );

    bool getCalled = false;
    std::optional< std::string > gotJson;
    QString getErr;
    QCOMPARE(
      client.getHotkeyActionsJsonAsync(
        nullptr,
        [&]( const std::optional< std::string > &raw, const QString &err ) {
          getCalled = true;
          gotJson = raw;
          getErr = err;
        } ),
      nullptr );
    QVERIFY( getCalled );
    QVERIFY( !gotJson.has_value() );
    QVERIFY( !getErr.isEmpty() );

    bool setCalled = false;
    bool setOk = true;
    QString setErr;
    QCOMPARE(
      client.setHotkeyActionAsync(
        "fn_f2",
        "lock_screen",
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
  }
};

QTEST_GUILESS_MAIN( TestLibUccDbusAsync )
#include "test_async_dbus.moc"

// SPDX-License-Identifier: GPL-3.0-or-later
#include "GuiAudit.hpp"

void GuiAudit::powerPolicySignalReachesClientWithoutPolling() {
    QSignalSpy spy(client.get(), &ucc::UccdClient::powerPolicyChanged);
    const QString json=R"({"real_power_source":"ac","current_mode":"bat","manual_mode":"bat"})";
    control("TestEmitPowerPolicy",{json});
    QTRY_COMPARE(spy.count(),1);
    QCOMPARE(spy.takeFirst().at(0).toString(),json);
  }
void GuiAudit::dashboardWaterCoolerSelectors() {
    ucc::SystemMonitor monitor(client.get());
    ucc::DashboardTab tab(&monitor,profiles.get(),true);
    auto *fan=tab.findChild<QComboBox*>("waterCoolerFanSelector");
    auto *pump=tab.findChild<QComboBox*>("waterCoolerPumpSelector");
    auto *cpuRpm=tab.findChild<QLabel*>("cpuFanRpmLabel");
    auto *gpuRpm=tab.findChild<QLabel*>("gpuFanRpmLabel");
    QVERIFY(fan);QVERIFY(pump);QVERIFY(cpuRpm);QVERIFY(gpuRpm);
    QVERIFY(cpuRpm->isHidden());QVERIFY(gpuRpm->isHidden());
    QStringList options;
    for(int i=0;i<fan->count();++i) options.append(fan->itemText(i));
    QCOMPARE(options,QStringList({"Auto","20%","40%","60%","70%","80%","90%","100%"}));
    QCOMPARE(pump->count(),4);
    QCOMPARE(pump->itemText(2),QString("8 V"));
    QCOMPARE(pump->itemData(2).toInt(),3);
    QVERIFY(stats().value("writes").toArray().isEmpty());
    tab.show();tab.setWaterCoolerEnabled(true);tab.refreshWaterCoolerStatus();
    QTRY_COMPARE_WITH_TIMEOUT(pump->currentData().toInt(),3,2200);
    QCOMPARE(fan->currentText(),QString("100%"));
    QVERIFY(stats().value("writes").toArray().isEmpty());
#ifdef UCC_READ_ONLY_PREVIEW
    fan->setCurrentIndex(2);QVERIFY(QMetaObject::invokeMethod(fan,"activated",Q_ARG(int,2)));
    pump->setCurrentIndex(3);QVERIFY(QMetaObject::invokeMethod(pump,"activated",Q_ARG(int,3)));
    QCOMPARE(fan->currentText(),QString("40%"));
    QCOMPARE(pump->currentText(),QString("11 V"));
    QVERIFY(stats().value("writes").toArray().isEmpty());
    const auto completedBefore=stats().value("completedReads").toObject();
    const int fanDoneBefore=completedBefore.value("GetWaterCoolerFanSpeed").toInt();
    const int pumpDoneBefore=completedBefore.value("GetWaterCoolerPumpLevel").toInt();
    tab.show();tab.setWaterCoolerEnabled(true);tab.refreshWaterCoolerStatus();
    QTRY_VERIFY_WITH_TIMEOUT(
      stats().value("completedReads").toObject().value("GetWaterCoolerFanSpeed").toInt()>fanDoneBefore
      && stats().value("completedReads").toObject().value("GetWaterCoolerPumpLevel").toInt()>pumpDoneBefore,
      2500);
    QCoreApplication::processEvents();
    QCOMPARE(fan->currentText(),QString("40%"));
    QCOMPARE(pump->currentText(),QString("11 V"));
    QVERIFY(stats().value("writes").toArray().isEmpty());
#endif
  }
void GuiAudit::dashboardSelectionsApplyImmediatelyFromAuto() {
    control("TestCoolerAuto",{true});control("TestCoolerEnabled",{true});
    ucc::SystemMonitor monitor(client.get());
    ucc::DashboardTab tab(&monitor,profiles.get(),true);tab.show();tab.setWaterCoolerEnabled(true);
    auto *fan=tab.findChild<QComboBox*>("waterCoolerFanSelector");
    auto *pump=tab.findChild<QComboBox*>("waterCoolerPumpSelector");
    QVERIFY(fan);QVERIFY(pump);tab.refreshWaterCoolerStatus();
    QTRY_COMPARE_WITH_TIMEOUT(fan->currentText(),QString("Auto"),2200);
    QVERIFY(fan->isEnabled());QVERIFY(pump->isEnabled());
    QVERIFY(stats().value("writes").toArray().isEmpty());
    fan->setCurrentIndex(2);QVERIFY(QMetaObject::invokeMethod(fan,"activated",Q_ARG(int,2)));
    pump->setCurrentIndex(3);QVERIFY(QMetaObject::invokeMethod(pump,"activated",Q_ARG(int,3)));
    fan->setCurrentIndex(0);QVERIFY(QMetaObject::invokeMethod(fan,"activated",Q_ARG(int,0)));
#ifdef UCC_READ_ONLY_PREVIEW
    QVERIFY(stats().value("writes").toArray().isEmpty());
#else
    QTRY_COMPARE(stats().value("writes").toArray(),QJsonArray({"SetWaterCoolerFanSpeed","SetWaterCoolerPumpVoltage","SetWaterCoolerAutoControl"}));
#endif
  }
void GuiAudit::displayingManualControlsMustNotStopCooling() {
    ucc::FanControlTab tab(client.get(),profiles.get(),true);
    tab.setWaterCoolerEnabled(true);tab.setWaterCoolerAutoControl(false);
    QVERIFY(QMetaObject::invokeMethod(&tab,"onConnected"));
    QVERIFY2(stats().value("writes").toArray().isEmpty(),"Loading connected manual controls must not send Off or 0% commands");
    tab.setWaterCoolerEnabled(false);
    QVERIFY2(stats().value("writes").toArray().isEmpty(),"Reflecting disabled state must not send hardware commands");
    // F-18: RGBState::Temperature UI item stays available, but D-Bus mode maps to Static (0), never 4.
    QCOMPARE(ucc::FanControlTab::dbusLedModeForState(ucc::RGBState::Static), 0);
    QCOMPARE(ucc::FanControlTab::dbusLedModeForState(ucc::RGBState::Breathe), 1);
    QCOMPARE(ucc::FanControlTab::dbusLedModeForState(ucc::RGBState::Colorful), 2);
    QCOMPARE(ucc::FanControlTab::dbusLedModeForState(ucc::RGBState::BreatheColor), 3);
    QCOMPARE(ucc::FanControlTab::dbusLedModeForState(ucc::RGBState::Temperature), 0);
    QCOMPARE(ucc::FanControlTab::dbusLedModeForState(ucc::RGBState::Temperature), static_cast<int>(ucc::RGBState::Static));
    QComboBox *ledCombo = nullptr;
    for (auto *combo : tab.findChildren<QComboBox *>()) {
      if (combo->findText(QStringLiteral("Temperature")) >= 0) { ledCombo = combo; break; }
    }
    QVERIFY(ledCombo != nullptr);
    const int tempIdx = ledCombo->findText(QStringLiteral("Temperature"));
    QVERIFY(tempIdx >= 0);
    QCOMPARE(ledCombo->itemData(tempIdx).toInt(), static_cast<int>(ucc::RGBState::Temperature));
#ifndef UCC_READ_ONLY_PREVIEW
    QCOMPARE(stats()["lastWaterCoolerLedMode"].toInt(), -1);
    ledCombo->setCurrentIndex(tempIdx);
    QCOMPARE(ucc::FanControlTab::dbusLedModeForState(static_cast<ucc::RGBState>(ledCombo->currentData().toInt())), 0);
    QTRY_VERIFY_WITH_TIMEOUT(stats().value("writes").toArray().contains(QStringLiteral("SetWaterCoolerLEDColor")), 2000);
    QCOMPARE(stats()["lastWaterCoolerLedMode"].toInt(), 0);
    QVERIFY(stats()["lastWaterCoolerLedMode"].toInt() != static_cast<int>(ucc::RGBState::Temperature));
    QCOMPARE(ledCombo->currentIndex(), tempIdx);
#endif
  }
void GuiAudit::waterPollingIsAsyncAndPreservesValuesOnFailure() {
    ucc::FanControlTab tab(client.get(),profiles.get(),true);
    tab.setWaterCoolerEnabled(true);tab.setWaterCoolerAutoControl(false);
    if (auto *coolingPages=tab.findChild<QTabWidget*>("coolingPages"))
      coolingPages->setCurrentIndex(1);
    tab.show();
    qint64 maxGap=0;QElapsedTimer elapsed;elapsed.start();qint64 previous=0;
    QTimer heartbeat;connect(&heartbeat,&QTimer::timeout,this,[&]{auto now=elapsed.elapsed();maxGap=std::max(maxGap,now-previous);previous=now;});heartbeat.start(10);
    auto *combo=pump(tab);QVERIFY(combo);
    QTRY_COMPARE_WITH_TIMEOUT(combo->currentText(),QString("8V"),2200);
    heartbeat.stop();
    QVERIFY2(maxGap<250,"Water status polling must not block the GUI event loop");
    QVERIFY(stats().value("writes").toArray().isEmpty());
    const auto statsBefore=stats();
    const int readsBefore=statsBefore.value("reads").toObject().value("GetWaterCoolerConnected").toInt();
    const auto completedBefore=statsBefore.value("completedReads").toObject();
    const int connDoneBefore=completedBefore.value("GetWaterCoolerConnected").toInt();
    const int pumpDoneBefore=completedBefore.value("GetWaterCoolerPumpLevel").toInt();
    const int fanDoneBefore=completedBefore.value("GetWaterCoolerFanSpeed").toInt();
    control("TestFailReads",{true});
    tab.hide();tab.show();
    QTRY_VERIFY_WITH_TIMEOUT(stats().value("reads").toObject().value("GetWaterCoolerConnected").toInt()>readsBefore,1000);
    const auto allCompleted=[&]{
      const auto done=stats().value("completedReads").toObject();
      return done.value("GetWaterCoolerConnected").toInt()>connDoneBefore
          && done.value("GetWaterCoolerPumpLevel").toInt()>pumpDoneBefore
          && done.value("GetWaterCoolerFanSpeed").toInt()>fanDoneBefore;
    };
    QTRY_VERIFY_WITH_TIMEOUT(allCompleted(),2000);
    QCoreApplication::processEvents();
    QVERIFY2(combo->isEnabled(),"A timeout must not be treated as a confirmed disconnection");
    QCOMPARE(combo->currentText(),QString("8V"));
    QVERIFY(stats().value("writes").toArray().isEmpty());
  }
void GuiAudit::dashboardBoundsOverlappingReads() {
    control("TestDelayReads",{600});
    const auto resetDelay=qScopeGuard([&]{ control("TestDelayReads",{0}); });
    ucc::SystemMonitor monitor;
    ucc::DashboardTab tab(&monitor,profiles.get(),true);tab.setWaterCoolerEnabled(true);tab.show();
    QElapsedTimer elapsed;elapsed.start();tab.refreshWaterCoolerStatus();
    QVERIFY2(elapsed.elapsed()<300,"Dashboard status refresh must be asynchronous");
    for(int i=0;i<20;++i) tab.refreshWaterCoolerStatus();
    QTRY_COMPARE_WITH_TIMEOUT(stats().value("reads").toObject().value("GetWaterCoolerConnected").toInt(),1,2000);
    QTRY_COMPARE_WITH_TIMEOUT(stats().value("completedReads").toObject().value("GetWaterCoolerConnected").toInt(),1,3000);
    QCoreApplication::processEvents();
    QCOMPARE(stats().value("reads").toObject().value("GetWaterCoolerConnected").toInt(),1);
  }
void GuiAudit::dashboardShowsDriverFailureAndClearsAfterRecovery() {
    control("TestVisualFixture");
    control("TestDriverHealth",{QString(R"({"healthy":false,"message":"Driver missing for current kernel"})")});
    ucc::MainWindow window;window.show();
    auto *banner=window.findChild<QLabel*>("driverHealthBanner");QVERIFY(banner);
    QTRY_VERIFY(!banner->isHidden());QVERIFY(banner->text().contains("Driver missing"));
    control("TestDriverHealth",{QString(R"({"healthy":true,"message":""})")});
    window.findChild<ucc::DashboardTab*>()->refreshDriverHealth();
    QTRY_VERIFY(banner->isHidden());
    QVERIFY(stats()["writes"].toArray().isEmpty());
#ifndef UCC_READ_ONLY_PREVIEW
    // F-40: ApplyProfile must not send a redundant EnableWaterCooler(false) when WC enable state is unchanged.
    auto *nav = window.findChild<QListWidget *>("navigation");
    if (nav) nav->setCurrentRow(1);
    auto *names = window.findChild<QComboBox *>("profileName");
    QVERIFY(names != nullptr);
    QTRY_VERIFY_WITH_TIMEOUT(names->count() > 0, 3000);
    QVERIFY(QMetaObject::invokeMethod(&window, "onApplyClicked", Qt::DirectConnection));
    QTRY_VERIFY_WITH_TIMEOUT(stats()["writes"].toArray().contains(QStringLiteral("ApplyProfile")), 2500);
    QTRY_VERIFY_WITH_TIMEOUT(
      window.statusBar() != nullptr
      && window.statusBar()->currentMessage().startsWith(QStringLiteral("Profile applied:")),
      2500);
    QCoreApplication::processEvents();
    QVERIFY2(!stats()["writes"].toArray().contains(QStringLiteral("EnableWaterCooler")),
             "ApplyProfile must not trigger redundant EnableWaterCooler when target state matches current state");
#endif
  }

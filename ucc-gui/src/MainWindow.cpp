// SPDX-License-Identifier: GPL-3.0-or-later
/*
 * This program is free software: you can redistribute it and/or modify
 * it under the terms of the GNU General Public License as published by
 * the Free Software Foundation, either version 3 of the License, or
 * (at your option) any later version.
 *
 * This program is distributed in the hope that it will be useful,
 * but WITHOUT ANY WARRANTY; without even the implied warranty of
 * MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.  See the
 * GNU General Public License for more details.
 *
 * You should have received a copy of the GNU General Public License
 * along with this program.  If not, see <https://www.gnu.org/licenses/>.
 */

#include "MainWindow.hpp"
#include "PowerDevicesTab.hpp"
#include "LightbarTab.hpp"
#include "SessionProcessesWidget.hpp"
#include <QVBoxLayout>
#include "FluentTheme.hpp"
#include "NotificationCenter.hpp"
#include "AboutPage.hpp"
#include "AppLogging.hpp"
#include "FluentSidebar.hpp"
#include "FluentEntrance.hpp"
#include "PreviewMode.hpp"
#include "DesktopPreferences.hpp"
#include "BatterySettingsWidget.hpp"
#include <QTabBar>
#include <QDialog>
#include <QFormLayout>
#include <QSignalBlocker>
#include <QThread>
#include <QTimer>
#include "AsyncRead.hpp"
#include <QHBoxLayout>
#include <QGridLayout>
#include <QScrollArea>
#include <QMessageBox>
#include <QShowEvent>
#include <QHideEvent>
#include <QDebug>
#include <QUuid>
#include <QJsonDocument>
#include <QJsonObject>
#include <QJsonArray>
#include <QDBusConnection>
#include <algorithm>
#include <cmath>
#include <set>
#include <optional>

namespace {
QLabel *addSidebarStatusRow(QVBoxLayout *layout, QLabel *text, const QString &marker = {},
                           const QString &status = "muted") {
  auto *row = new QWidget;
  auto *line = new QHBoxLayout(row);
  line->setContentsMargins(0,0,0,0);line->setSpacing(8);
  auto *indicator = new QLabel(marker);
  indicator->setObjectName("sidebarStatusIndicator");indicator->setFixedWidth(12);
  indicator->setAlignment(Qt::AlignLeft | Qt::AlignTop);indicator->setProperty("status",status);
  text->setObjectName("sidebarStatusText");text->setWordWrap(true);
  line->addWidget(indicator);line->addWidget(text,1);layout->addWidget(row);
  return indicator;
}

bool selectComboByData(QComboBox *combo, const QString &data) {
  if (!combo || data.isEmpty()) return false;
  const int idx = combo->findData(data);
  if (idx < 0) return false;
  const QSignalBlocker blocked(combo);
  combo->setCurrentIndex(idx);
  return true;
}

QString formatFreqGHz(int freqKHz) {
  return QString::number(freqKHz / 1000000.0, 'f', 2) + QStringLiteral(" GHz");
}

bool parseValidCpuFrequencyLimits(const QString &jsonStr, int &minKHz, int &maxKHz) {
  const QJsonDocument limDoc = QJsonDocument::fromJson(jsonStr.toUtf8());
  if (!limDoc.isObject() || limDoc.object().isEmpty())
    return false;
  const QJsonObject limitsObj = limDoc.object();
  const int parsedMinKHz = limitsObj.value(QStringLiteral("min")).toInt(-1);
  const int parsedMaxKHz = limitsObj.value(QStringLiteral("max")).toInt(-1);
  if (parsedMinKHz <= 0 || parsedMaxKHz < parsedMinKHz)
    return false;
  minKHz = parsedMinKHz;
  maxKHz = parsedMaxKHz;
  return true;
}

QString defaultHotkeyAction(const QString &key) {
  return (key == QLatin1String("mode_button")) ? QStringLiteral("firmware") : QStringLiteral("default");
}

QVector<FanCurveEditorWidget::Point> parseFanCurvePoints(const QJsonArray &arr) {
  QVector<FanCurveEditorWidget::Point> points;
  points.reserve(arr.size());
  for (const QJsonValue &v : arr) {
    if (!v.isObject()) continue;
    const QJsonObject o = v.toObject();
    const QJsonValue t = o.value(QLatin1String("temp"));
    const QJsonValue s = o.value(QLatin1String("speed"));
    if (!t.isDouble() || !s.isDouble()) continue;
    const double td = t.toDouble();
    const double sd = s.toDouble();
    if (!std::isfinite(td) || !std::isfinite(sd)) continue;
    if (td < -20.0 || td > 150.0 || sd < 0.0 || sd > 100.0) continue;
    points.append({td, sd});
  }
  return points;
}

QJsonArray serializeFanCurvePoints(const FanCurveEditorWidget *editor, bool roundValues) {
  QJsonArray arr;
  if (!editor) return arr;
  for (const auto &p : editor->points()) {
    QJsonObject o;
    if (roundValues) {
      o["temp"] = qRound(p.temp);
      o["speed"] = qRound(p.duty);
    } else {
      o["temp"] = p.temp;
      o["speed"] = p.duty;
    }
    arr.append(o);
  }
  return arr;
}

QJsonArray serializePumpCurvePoints(const PumpCurveEditorWidget *editor, bool roundValues) {
  QJsonArray arr;
  if (!editor) return arr;
  for (const auto &p : editor->points()) {
    QJsonObject o;
    o["temp"] = roundValues ? QJsonValue(qRound(p.temp)) : QJsonValue(p.temp);
    o["speed"] = p.level;
    arr.append(o);
  }
  return arr;
}
}

namespace ucc
{

MainWindow::MainWindow( QWidget *parent )
  : QMainWindow( parent )
  , m_UccdClient( std::make_unique< UccdClient >( nullptr ) )
  , m_profileManager( std::make_unique< ProfileManager >( m_UccdClient.get(), nullptr, true ) )
  , m_systemMonitor( std::make_unique< SystemMonitor >( m_UccdClient.get(), nullptr ) )
{

  // Defer D-Bus capability queries asynchronously so MainWindow construction never blocks the UI thread (`N12`).
  m_waterCoolerSupported = ( m_UccdClient && m_UccdClient->isConnected() );

  setWindowTitle( "ucc-rusted" );
  resize(1280,900);
  if (readOnlyPreview) setWindowTitle("ucc-rusted · Read-only preview");

  setAttribute(Qt::WA_TranslucentBackground);
  setupUI();

  // Connect signals after UI elements are created but before loading data
  connectSignals();

  auto *statusLayout=findChild<QVBoxLayout *>("sidebarStatusLayout");
  // Status information lives in the navigation footer.
  // Water cooler status indicator (left of the connection indicator)
  m_waterCoolerStatusBarLabel = new QLabel( this );
  m_waterCoolerStatusBarLabel->setTextFormat( Qt::PlainText );
  m_waterCoolerStatusBarLabel->setWordWrap(true);
  addSidebarStatusRow(statusLayout,m_waterCoolerStatusBarLabel,"●","accent");
  if ( auto *row = m_waterCoolerStatusBarLabel->parentWidget() )
    row->setVisible( m_waterCoolerSupported );

  connect( m_dashboardTab, &DashboardTab::waterCoolerStatusChanged,
           m_waterCoolerStatusBarLabel, &QLabel::setText );
  if ( m_waterCoolerSupported )
  {
    // Populate the label with the current status immediately
    m_dashboardTab->refreshWaterCoolerStatus();
  }

  m_connectionLabel = new QLabel( this );
  m_connectionLabel->setTextFormat( Qt::PlainText );
  addSidebarStatusRow(statusLayout,m_connectionLabel);
  statusBar()->hide();
  // Set initial connection state
  onUccdConnectionChanged( m_UccdClient->isConnected() );
  statusBar()->showMessage( "Ready" );

  QDBusConnection::systemBus().connect(
    QStringLiteral( "org.freedesktop.login1" ),
    QStringLiteral( "/org/freedesktop/login1" ),
    QStringLiteral( "org.freedesktop.login1.Manager" ),
    QStringLiteral( "PrepareForSleep" ),
    this,
    SLOT( onPrepareForSleep(bool) ) );

  // Startup complete - allow hardware interaction and kick off initial async profile load
  // without blocking the UI thread on synchronous D-Bus reads (#71).
  m_initializing = false;

  if ( m_UccdClient && m_UccdClient->isConnected() )
    m_profileManager->refreshAsync();

  // Start monitoring since dashboard is the first tab
  updateMonitoringActivity();
}

MainWindow::~MainWindow()
{
  m_closing = true;
  QObject::disconnect( FluentTheme::events(), nullptr, this, nullptr );
  for ( auto *child : findChildren< QObject * >() )
  {
    QObject::disconnect( FluentTheme::events(), nullptr, child, nullptr );
    QObject::disconnect( child, nullptr, this, nullptr );
  }
  if ( m_systemMonitor )
  {
    m_systemMonitor->setMonitoringActive( false );
    QObject::disconnect( m_systemMonitor.get(), nullptr, this, nullptr );
  }
  if ( m_profileManager )
    QObject::disconnect( m_profileManager.get(), nullptr, this, nullptr );
  if ( m_UccdClient )
    QObject::disconnect( m_UccdClient.get(), nullptr, this, nullptr );
  if ( auto *sb = statusBar() )
    QObject::disconnect( sb, &QStatusBar::messageChanged, this, nullptr );
  // Destroy central widget (and all tabs holding raw pointers to services)
  // BEFORE destroying the unique_ptr service objects.
  delete takeCentralWidget();
  m_systemMonitor.reset();
  m_profileManager.reset();
  m_UccdClient.reset();
}

void MainWindow::showEvent(QShowEvent *event)
{
  QMainWindow::showEvent(event);
  updateMonitoringActivity();
  if(m_entrance) m_entrance->play();
}

void MainWindow::hideEvent(QHideEvent *event)
{
  QMainWindow::hideEvent(event);
  updateMonitoringActivity();
}

void MainWindow::closeEvent(QCloseEvent *event)
{
  m_closing = true;
  resetAllAsyncOps();
  if ( m_fanControlTab )
    m_fanControlTab->resetAllAsyncOpsOnDisconnect();
  QMainWindow::closeEvent( event );
}

void MainWindow::changeEvent(QEvent *event)
{
  QMainWindow::changeEvent(event);
  if (event->type() == QEvent::WindowStateChange) updateMonitoringActivity();
}

void MainWindow::updateMonitoringActivity()
{
  if (!m_tabs || !m_systemMonitor) return;
  const bool visible = isVisible() && !isMinimized();
  const int index = m_tabs->currentIndex();
  const int fanIndex = m_fanControlTab ? m_tabs->indexOf(m_fanControlTab) : -1;
  m_systemMonitor->setMonitoringActive(visible && (index == 0 || index == fanIndex));
  if (m_dashboardTab)
    m_dashboardTab->setActive(visible && index == 0);
  if (m_monitorTab)
    m_monitorTab->setMonitoringActive(visible && index == m_tabs->indexOf(m_monitorTab));
  if(auto *processes=findChild<SessionProcessesWidget*>()) {
    QWidget *currentTab = m_tabs->widget(index);
    processes->monitor()->setActive(visible && currentTab && currentTab->isAncestorOf(processes));
  }
}

void MainWindow::setupUI()
{
  // Create tab widget
  m_tabs = new QTabWidget( this );
  m_tabs->setObjectName("pages");
  m_tabs->tabBar()->hide();
  auto *shell=new QWidget(this);
  auto *shellLayout=new QHBoxLayout(shell);
  shellLayout->setContentsMargins(0,0,0,0); shellLayout->setSpacing(0);
  auto *sidebar=new FluentSidebar(shell);
  sidebar->setFixedWidth(250);
  auto *sideLayout=new QVBoxLayout(sidebar);sideLayout->setContentsMargins(12,28,12,20);
  auto *brand=new QLabel("ucc-rusted",sidebar);brand->setObjectName("brand");
  sideLayout->addWidget(brand);sideLayout->addSpacing(12);
  m_sidebarDeviceLabel=new QLabel("ucc-rusted",sidebar);m_sidebarDeviceLabel->setTextFormat(Qt::PlainText);m_sidebarDeviceLabel->setWordWrap(true);m_sidebarDeviceLabel->setObjectName("muted");
  sideLayout->addWidget(m_sidebarDeviceLabel);sideLayout->addSpacing(20);
  auto *navigation=new QListWidget(sidebar);navigation->setObjectName("navigation");
  navigation->setIconSize(QSize(24,24));
  const QStringList labels={"Overview","Profiles","Cooler Settings","Watercool Settings","Monitor","Lighting","Power & Devices","Battery & Processes","Experimental"};
  for(const auto &label:labels) new QListWidgetItem(FluentTheme::icon(label),label,navigation);
  sideLayout->addWidget(navigation,1);
  m_aboutNavButton=new QPushButton(FluentTheme::icon("About"),"About",sidebar);
  m_aboutNavButton->setObjectName("aboutNavigation");
  m_aboutNavButton->setCheckable(true);
  m_aboutNavButton->setIconSize(QSize(24,24));
  sideLayout->addSpacing(4);
  sideLayout->addWidget(m_aboutNavButton);
  auto *footer=new QWidget(sidebar);footer->setObjectName("sidebarFooter");
  auto *statusLayout=new QVBoxLayout(footer);statusLayout->setObjectName("sidebarStatusLayout");statusLayout->setContentsMargins(12,16,12,0);statusLayout->setSpacing(8);
  if(readOnlyPreview) {
    auto *badge=new QLabel("Read-only preview",footer);badge->setObjectName("previewBadge");
    badge->setToolTip("Hardware and settings commands are blocked in this build.");statusLayout->addWidget(badge);
  }
  m_sidebarConnectionLabel=new QLabel(footer);
  m_sidebarConnectionIndicator=addSidebarStatusRow(statusLayout,m_sidebarConnectionLabel,"●");
  sideLayout->addWidget(footer);
  m_resumeGraceTimer = new QTimer( this );
  m_resumeGraceTimer->setSingleShot( true );
  m_resumeGraceTimer->setInterval( 15000 );
  connect( m_resumeGraceTimer, &QTimer::timeout, this, [this] {
    if ( m_closing || !m_resumingFromSleep )
      return;
    m_resumingFromSleep = false;
    const bool connected = m_UccdClient && m_UccdClient->isConnected();
    updateSidebarConnectionStatus( connected );
    if ( m_connectionLabel && !connected )
      m_connectionLabel->setText( QStringLiteral( "Profile: —" ) );
    else
      updateConnectionStatusLabel();
  } );
  updateSidebarConnectionStatus(m_UccdClient->isConnected());
  connect(m_UccdClient.get(),&UccdClient::connectionStatusChanged,this,&MainWindow::updateSidebarConnectionStatus);
  shellLayout->addWidget(sidebar);
  auto *content=new QWidget(shell);content->setObjectName("contentPane");content->setAttribute(Qt::WA_StyledBackground);auto *contentLayout=new QVBoxLayout(content);
  contentLayout->setContentsMargins(24,24,24,16);contentLayout->setSpacing(16);
  auto *heading=new QLabel("Overview",content);heading->setObjectName("pageTitle");
  auto *headerRow=new QHBoxLayout;headerRow->addWidget(heading,1);
  auto *powerMode = new QComboBox(content);
  powerMode->setObjectName("powerModeSelector");
  powerMode->setAccessibleName("Power mode");
  powerMode->addItem("Auto", "auto");
  powerMode->addItem("AC", "ac");
  powerMode->addItem("Type-C", "type_c");
  powerMode->addItem("Battery", "bat");
  powerMode->setEnabled(!readOnlyPreview && m_UccdClient->isConnected());
  QPointer<QComboBox> powerModeGuard(powerMode);
  auto showPowerPolicy = [this, powerModeGuard](const QString &json) {
    if (m_closing || !powerModeGuard) return;
    const auto policy = QJsonDocument::fromJson(json.toUtf8()).object();
    if (policy.isEmpty()) return;
    m_powerModeOp.invalidateReads();
    const QSignalBlocker blocker(powerModeGuard);
    powerModeGuard->setCurrentIndex(qMax(0, powerModeGuard->findData(policy["manual_mode"].toString("auto"))));
    powerModeGuard->setToolTip(QString("Source: %1 · Effective mode: %2 · Profile state: %3")
      .arg(policy["real_power_source"].toString().toHtmlEscaped(),
           policy["current_mode"].toString().toHtmlEscaped(),
           policy["profile_state"].toString().toHtmlEscaped()));
  };
  auto refreshPowerPolicy = [this, showPowerPolicy] {
    if (m_closing) return;
    const quint64 gen = m_powerModeOp.beginRead();
    readUccdAsync(this, QStringLiteral("GetPowerPolicyJSON"), {}, [this, gen, showPowerPolicy](std::optional<QVariant> val) {
      if (m_closing || !m_powerModeOp.isCurrentRead(gen) || m_powerModeOp.busy || !val) return;
      showPowerPolicy(val->toString());
    });
  };
  connect(m_UccdClient.get(), &UccdClient::powerPolicyChanged, this, showPowerPolicy);
  connect(m_UccdClient.get(), &UccdClient::connectionStatusChanged, this,
    [this, powerModeGuard, refreshPowerPolicy](bool connected) {
      if (m_closing || !powerModeGuard) return;
      m_powerModeOp.reset();
      if (!connected) {
        powerModeGuard->setEnabled(false);
        return;
      }
      powerModeGuard->setEnabled(!readOnlyPreview);
      refreshPowerPolicy();
    });
  connect(powerMode, QOverload<int>::of(&QComboBox::activated), this,
    [this, powerModeGuard, refreshPowerPolicy](int index) {
      if (m_closing || readOnlyPreview || m_powerModeOp.busy || !m_UccdClient || !m_UccdClient->isConnected() || !powerModeGuard) return;
      const quint64 gen = m_powerModeOp.begin();
      powerModeGuard->setEnabled(false);
      m_UccdClient->setManualPowerModeAsync(powerModeGuard->itemData(index).toString().toStdString(), this,
        [this, gen, powerModeGuard, refreshPowerPolicy](bool ok, const QString &errMsg) {
          if (m_closing || !m_powerModeOp.isCurrent(gen)) return;
          m_powerModeOp.finish(gen);
          if (!powerModeGuard) return;
          powerModeGuard->setEnabled(m_UccdClient && m_UccdClient->isConnected() && !readOnlyPreview);
          if (!ok) {
            qWarning() << "SetManualPowerMode failed:" << errMsg;
            statusBar()->showMessage(errMsg.isEmpty() ? QStringLiteral("Could not change power mode") : QStringLiteral("Could not change power mode: %1").arg(errMsg));
            refreshPowerPolicy();
          }
        });
    });
  refreshPowerPolicy();
  headerRow->addWidget(powerMode);
  auto *themeToggle=new QPushButton(content);themeToggle->setObjectName("themeToggle");themeToggle->setFixedSize(36,34);themeToggle->setIconSize(QSize(22,22));themeToggle->setStyleSheet("padding: 5px;");
  themeToggle->setAccessibleName("Interface theme");
  auto *notificationBell=new QPushButton(content);notificationBell->setObjectName("notificationBell");
  notificationBell->setFixedSize(36,34);notificationBell->setIconSize(QSize(22,22));notificationBell->setStyleSheet("padding: 5px;");
  auto *notifications=new NotificationCenter(notificationBell,this);
  headerRow->addWidget(notificationBell,0,Qt::AlignTop);
  QPointer<QListWidget> navGuard(navigation);
  QPointer<NotificationCenter> notifGuard(notifications);
  connect(statusBar(), &QStatusBar::messageChanged, this, [this, notifGuard, navGuard](const QString &message){
    if (m_closing || !navGuard || !notifGuard) return;
    const int row = navGuard->currentRow();
    const QString section = (m_aboutNavButton && m_aboutNavButton->isChecked())
      ? QStringLiteral("About")
      : (row >= 0 && navGuard->item(row) ? navGuard->item(row)->text() : QStringLiteral("ucc-rusted"));
    notifGuard->addEvent(section, message);
    if (AppLogging::isEnabled() && !message.trimmed().isEmpty() && message != "Ready")
      qInfo().noquote() << "[UI]" << section << message;
  });
  headerRow->addWidget(themeToggle,0,Qt::AlignTop);contentLayout->addLayout(headerRow);
  QPointer<QPushButton> themeToggleGuard(themeToggle);
  QPointer<FluentSidebar> sidebarGuard(sidebar);
  auto refreshTheme = [this, themeToggleGuard, navGuard, sidebarGuard]{
    if (m_closing || !themeToggleGuard || !navGuard || !sidebarGuard) return;
    themeToggleGuard->setIcon(FluentTheme::icon(FluentTheme::modeLabel()));
    themeToggleGuard->setAccessibleName("Theme: " + FluentTheme::modeLabel());
    themeToggleGuard->setToolTip("Theme: " + FluentTheme::modeLabel() + " · Light → Dark → Auto (system theme)");
    for (int i = 0; i < navGuard->count(); ++i)
      navGuard->item(i)->setIcon(FluentTheme::icon(navGuard->item(i)->text()));
    if (m_aboutNavButton) m_aboutNavButton->setIcon(FluentTheme::icon("About"));
    sidebarGuard->update();
  };
  connect(themeToggle, &QPushButton::clicked, this, [this]{
    if (m_closing) return;
    using FluentTheme::Mode;
    const auto next = FluentTheme::mode() == Mode::Light ? Mode::Dark : FluentTheme::mode() == Mode::Dark ? Mode::Auto : Mode::Light;
    FluentTheme::setMode(next);
  });
  connect(FluentTheme::events(), &FluentTheme::ThemeEvents::changed, this, refreshTheme);
  refreshTheme();
  auto *subtitle=new QLabel("Your system at a glance",content);subtitle->setObjectName("subtitle");subtitle->setWordWrap(true);contentLayout->addWidget(subtitle);
  contentLayout->addWidget(m_tabs,1);shellLayout->addWidget(content,1);setCentralWidget(shell);
  m_entrance=new FluentEntrance(content);
  QPointer<QLabel> headingGuard(heading);
  QPointer<QLabel> subtitleGuard(subtitle);
  auto showNavigationHeading = [this, headingGuard, subtitleGuard, labels](int row) {
    if (m_closing || !headingGuard || !subtitleGuard) return;
    if (row == 9) {
      headingGuard->setText("About");
      subtitleGuard->setText("Build information, project origins and open-source acknowledgements");
      return;
    }
    if (row < 0 || row >= labels.size()) return;
    headingGuard->setText(labels[row]);
    const QStringList descriptions = {"Your system at a glance", "Power, cooling and lighting in one profile", "Shape CPU and GPU cooling for your profile", "Water cooling, pump and lighting controls", "Live system telemetry", "Keyboard backlight, lightbar and chassis logo lighting", "CPU, modules and device policies for every power source", "Battery power and your NVIDIA processes", "Preview and experimental settings under development"};
    subtitleGuard->setText(descriptions.value(row));
  };
  connect(navigation, &QListWidget::currentRowChanged, this, [this, showNavigationHeading](int row){
    if (m_closing) return;
    if (row < 0 || row > 8) return;
    const int pages[] = {0, 1, 2, 2, 3, 4, 5, 6, 7};
    if (row == 3 && !m_waterCoolerSupported) return;
    if (m_aboutNavButton) {
      const QSignalBlocker blockAbout(m_aboutNavButton);
      m_aboutNavButton->setChecked(false);
    }
    if (m_fanControlTab && (row == 2 || row == 3)) {
      m_fanControlTab->setWaterCoolerMode(row == 3);
      if ( auto *coolingPages = m_fanControlTab->findChild<QTabWidget *>( QStringLiteral( "coolingPages" ) ) ) {
        if ( row == 3 && coolingPages->count() > 1 )
          coolingPages->setTabVisible( 1, true );
        coolingPages->setCurrentIndex( row - 2 );
      }
    }
    const bool samePage = m_tabs->currentIndex() == pages[row];
    m_tabs->setCurrentIndex(pages[row]); showNavigationHeading(row);
    if (row == 2 || row == 3) updateFanCrosshairs();
    if (samePage && m_entrance) m_entrance->play();
  });
  connect(m_aboutNavButton, &QPushButton::clicked, this, [this, navGuard, showNavigationHeading]{
    if (m_closing || !navGuard) return;
    const QSignalBlocker blockNav(navGuard);
    navGuard->clearSelection();
    navGuard->setCurrentRow(-1);
    if (m_aboutNavButton) {
      const QSignalBlocker blockAbout(m_aboutNavButton);
      m_aboutNavButton->setChecked(true);
    }
    const bool samePage = m_tabs->currentIndex() == 8;
    m_tabs->setCurrentIndex(8); showNavigationHeading(9);
    if (samePage && m_entrance) m_entrance->play();
  });
  connect(m_tabs, &QTabWidget::currentChanged, this, [this, navGuard, showNavigationHeading](int index){
    if (m_closing || !navGuard) return;
    if (index < 0 || index > 8) return;
    if (index == 8) {
      const QSignalBlocker blockNav(navGuard);
      navGuard->clearSelection();
      navGuard->setCurrentRow(-1);
      if (m_aboutNavButton) {
        const QSignalBlocker blockAbout(m_aboutNavButton);
        m_aboutNavButton->setChecked(true);
      }
      showNavigationHeading(9);
      if (m_entrance) m_entrance->play();
      return;
    }
    if (m_aboutNavButton) {
      const QSignalBlocker blockAbout(m_aboutNavButton);
      m_aboutNavButton->setChecked(false);
    }
    int row = index < 3 ? index : index + 1;
    if (index == 2 && m_fanControlTab) {
      if ( auto *coolingPages = m_fanControlTab->findChild<QTabWidget *>( QStringLiteral( "coolingPages" ) ) )
        row = 2 + coolingPages->currentIndex();
    }
    const QSignalBlocker blocked(navGuard); navGuard->setCurrentRow(row); showNavigationHeading(row);
    if (m_entrance) m_entrance->play();
  });
  // Connect tab changes to control monitoring
  connect( m_tabs, &QTabWidget::currentChanged, this, &MainWindow::onTabChanged );

  // System hardware info is fetched asynchronously in fetchStartupCapabilities() (#71).
  // Now create DashboardTab (daemon-backed water cooler; no controller pointer)
  m_dashboardTab = new DashboardTab( m_systemMonitor.get(), m_profileManager.get(), m_waterCoolerSupported, this );
  m_tabs->addTab( m_dashboardTab, "Dashboard" );
  setupProfilesPage();

  // Place the Fan Control tab directly after Profiles and rename it
  setupFanControlTab();

  // Add Monitoring graph tab
  m_monitorTab = new MonitorTab( m_UccdClient.get(), this );
  m_tabs->addTab( m_monitorTab, "Monitor" );

  setupLightingPage();
  auto *powerDevices=new PowerDevicesTab(m_UccdClient.get(),this);
  connect(powerDevices, &PowerDevicesTab::message, this, [this](const QString &text){
    if (m_closing) return;
    statusBar()->showMessage(text);
  });
  m_tabs->addTab(powerDevices,"Power & Devices");
  auto *desktopScroll=new QScrollArea;desktopScroll->setWidgetResizable(true);desktopScroll->setFrameShape(QFrame::NoFrame);
  auto *desktopPage=new QWidget;auto *desktopLayout=new QVBoxLayout(desktopPage);desktopLayout->setContentsMargins(0,0,0,0);
  auto *minimized=new QCheckBox("Start Control Center minimized");minimized->setObjectName("startMinimized");minimized->setChecked(startMinimizedPreference());minimized->setEnabled(!readOnlyPreview);desktopLayout->addWidget(minimized);
  connect(minimized,&QCheckBox::toggled,this,[](bool value){if(!readOnlyPreview) QSettings("UniwillControlCenter","desktop").setValue("startMinimized",value);});
  auto *refreshHints=new QCheckBox("Offer display refresh changes on KDE / Hyprland");refreshHints->setObjectName("refreshRateNotifications");refreshHints->setChecked(readOnlyPreview || QSettings("UniwillControlCenter","desktop").value("refreshRateNotifications",true).toBool());refreshHints->setEnabled(!readOnlyPreview);desktopLayout->addWidget(refreshHints);
  connect(refreshHints,&QCheckBox::toggled,this,[](bool value){if(!readOnlyPreview) QSettings("UniwillControlCenter","desktop").setValue("refreshRateNotifications",value);});
  desktopLayout->addWidget(new BatterySettingsWidget(m_UccdClient.get(),desktopPage));
  auto *processes=new SessionProcessesWidget({},nullptr,desktopPage);processes->setMinimumHeight(260);desktopLayout->addWidget(processes,1);
  connect(processes, &SessionProcessesWidget::message, this, [this](const QString &text){
    if (m_closing) return;
    statusBar()->showMessage(text);
  });
  desktopScroll->setWidget(desktopPage);
  m_tabs->addTab(desktopScroll,"Battery & Processes");
  m_experimentalRisksAccepted = QSettings("UniwillControlCenter", "desktop")
      .value("experimentalRisksAcceptedPermanently", false).toBool();
  auto *experimentalScroll = new QScrollArea;
  experimentalScroll->setWidgetResizable(true);
  experimentalScroll->setFrameShape(QFrame::NoFrame);
  experimentalScroll->setObjectName("experimentalPage");
  auto *experimentalContent = new QWidget;
  auto *experimentalLayout = new QVBoxLayout(experimentalContent);
  experimentalLayout->setContentsMargins(0, 0, 0, 0);
  experimentalLayout->setSpacing(12);

  auto *experimentalWarningCard = FluentTheme::createCard();
  experimentalWarningCard->setProperty("role", "experimentalWarningCard");
  auto *experimentalWarningLayout = new QVBoxLayout(experimentalWarningCard);
  experimentalWarningLayout->setContentsMargins(20, 16, 20, 16);
  experimentalWarningLayout->setSpacing(8);
  auto *experimentalTitle = new QLabel("Experimental features");
  experimentalTitle->setObjectName("cardTitle");
  experimentalWarningLayout->addWidget(experimentalTitle);
  auto *experimentalBanner = new QLabel(
      "Options in this tab are experimental, unstable, and may modify firmware/BIOS state (such as Display MUX). "
      "All controls stay locked until you accept the risks.");
  experimentalBanner->setObjectName("experimentalBanner");
  experimentalBanner->setWordWrap(true);
  experimentalWarningLayout->addWidget(experimentalBanner);
  m_experimentalUnlockButton = new QPushButton("I accept the risks — unlock Experimental");
  m_experimentalUnlockButton->setObjectName("experimentalUnlockButton");
  m_experimentalUnlockButton->setProperty("primary", true);
  connect(m_experimentalUnlockButton, &QPushButton::clicked, this, &MainWindow::promptExperimentalRisks);
  experimentalWarningLayout->addWidget(m_experimentalUnlockButton, 0, Qt::AlignLeft);
  experimentalLayout->addWidget(experimentalWarningCard);

  m_experimentalOptionsCard = FluentTheme::createCard();
  m_experimentalOptionsCard->setProperty("role", "experimentalOptionsCard");
  auto *experimentalOptionsLayout = new QVBoxLayout(m_experimentalOptionsCard);
  experimentalOptionsLayout->setContentsMargins(20, 18, 20, 18);
  experimentalOptionsLayout->setSpacing(12);
  auto *muxTitle = new QLabel("Display MUX Switch");
  muxTitle->setObjectName("cardTitle");
  experimentalOptionsLayout->addWidget(muxTitle);
  auto *muxDesc = new QLabel(
      "Switch the hardware display multiplexer BIOS boot mode (ACPI MXDM). "
      "Changes take effect after a full reboot.");
  muxDesc->setObjectName("muted");
  muxDesc->setWordWrap(true);
  experimentalOptionsLayout->addWidget(muxDesc);
  auto *muxForm = new QFormLayout();
  muxForm->setContentsMargins(0, 4, 0, 4);
  muxForm->setSpacing(10);
  m_muxActiveGpuLabel = new QLabel("—");
  m_muxActiveGpuLabel->setObjectName("muxActiveGpuLabel");
  muxForm->addRow("Active display GPU", m_muxActiveGpuLabel);
  m_muxBootModeCombo = new QComboBox();
  m_muxBootModeCombo->setObjectName("muxBootModeCombo");
  m_muxBootModeCombo->addItem("Dynamic (Advanced Optimus)", "dynamic");
  m_muxBootModeCombo->addItem("dGPU Only (Discrete)", "dgpu_only");
  m_muxBootModeCombo->addItem("iGPU Only (Integrated)", "igpu_only");
  m_muxBootModeCombo->addItem("MSHybrid (Optimus)", "mshybrid");
  muxForm->addRow("BIOS boot mode", m_muxBootModeCombo);
  experimentalOptionsLayout->addLayout(muxForm);
  auto *muxButtons = new QHBoxLayout();
  m_muxReloadButton = new QPushButton("Reload");
  m_muxReloadButton->setObjectName("muxReloadButton");
  muxButtons->addWidget(m_muxReloadButton);
  muxButtons->addStretch(1);
  m_muxApplyButton = new QPushButton("Apply MUX mode (requires reboot)");
  m_muxApplyButton->setObjectName("muxApplyButton");
  m_muxApplyButton->setProperty("primary", true);
  muxButtons->addWidget(m_muxApplyButton);
  experimentalOptionsLayout->addLayout(muxButtons);
  m_muxStatusLabel = new QLabel("Waiting for daemon…");
  m_muxStatusLabel->setObjectName("muxStatusLabel");
  m_muxStatusLabel->setTextFormat(Qt::PlainText);
  m_muxStatusLabel->setWordWrap(true);
  experimentalOptionsLayout->addWidget(m_muxStatusLabel);
  connect(m_muxReloadButton, &QPushButton::clicked, this, &MainWindow::refreshMuxState);
  connect(m_muxApplyButton, &QPushButton::clicked, this, &MainWindow::applyMuxBootMode);
  experimentalLayout->addWidget(m_experimentalOptionsCard);

  m_modeButtonCard = FluentTheme::createCard();
  m_modeButtonCard->setProperty("role", "modeButtonCard");
  auto *modeButtonLayout = new QVBoxLayout(m_modeButtonCard);
  modeButtonLayout->setContentsMargins(20, 18, 20, 18);
  modeButtonLayout->setSpacing(12);
  auto *modeBtnTitle = new QLabel("Hardware Hotkeys");
  modeBtnTitle->setObjectName("cardTitle");
  modeButtonLayout->addWidget(modeBtnTitle);
  auto *modeBtnDesc = new QLabel(
      "Remap laptop WMI hardware hotkeys to custom actions. Changes are saved and applied immediately.");
  modeBtnDesc->setObjectName("muted");
  modeBtnDesc->setWordWrap(true);
  modeButtonLayout->addWidget(modeBtnDesc);
  auto *modeBtnForm = new QFormLayout();
  modeBtnForm->setContentsMargins(0, 4, 0, 4);
  modeBtnForm->setSpacing(10);
  const QList<QPair<QString, QString>> hotkeySpecs = {
    { QStringLiteral("mode_button"), QStringLiteral("Performance Mode (0x00B0)") },
    { QStringLiteral("fn_f2"),       QStringLiteral("Fn+F2 (Win-Lock)") },
    { QStringLiteral("fn_f4"),       QStringLiteral("Fn+F4 (0x00A4)") },
    { QStringLiteral("fn_f6"),       QStringLiteral("Fn+F6 (Kbd Brightness −)") },
    { QStringLiteral("fn_f7"),       QStringLiteral("Fn+F7 (Kbd Brightness +)") },
    { QStringLiteral("camera"),      QStringLiteral("Camera (Sc / 0x00CF)") },
    { QStringLiteral("fan_boost"),   QStringLiteral("Fan Boost (0x00A7)") },
  };
  const QList<QPair<QString, QString>> commonActions = {
    { QStringLiteral("Disabled"),          QStringLiteral("disabled") },
    { QStringLiteral("Lock screen"),       QStringLiteral("lock_screen") },
    { QStringLiteral("Cycle UCC profiles"),QStringLiteral("cycle_profiles") },
    { QStringLiteral("Toggle Custom Max"), QStringLiteral("toggle_custom_max") },
    { QStringLiteral("Toggle webcam"),     QStringLiteral("toggle_webcam") },
    { QStringLiteral("Toggle Win-Lock"),   QStringLiteral("toggle_win_lock") },
    { QStringLiteral("Emit F13"),          QStringLiteral("emit_key_f13") },
    { QStringLiteral("Emit F14"),          QStringLiteral("emit_key_f14") },
    { QStringLiteral("Emit F15"),          QStringLiteral("emit_key_f15") },
    { QStringLiteral("Emit F16"),          QStringLiteral("emit_key_f16") },
    { QStringLiteral("Emit F17"),          QStringLiteral("emit_key_f17") },
    { QStringLiteral("Emit F18"),          QStringLiteral("emit_key_f18") },
    { QStringLiteral("Emit F19"),          QStringLiteral("emit_key_f19") },
    { QStringLiteral("Emit F20"),          QStringLiteral("emit_key_f20") },
  };
  for (const auto &spec : hotkeySpecs) {
    const QString &key = spec.first;
    const QString &label = spec.second;
    const bool isModeBtn = (key == QLatin1String("mode_button"));
    auto *combo = new QComboBox();
    combo->setObjectName(isModeBtn ? QStringLiteral("modeButtonActionCombo")
                                   : QStringLiteral("hotkeyAction_%1").arg(key));
    if (isModeBtn)
      combo->addItem(QStringLiteral("Firmware default"), QStringLiteral("firmware"));
    else
      combo->addItem(QStringLiteral("System default"), QStringLiteral("default"));
    for (const auto &act : commonActions)
      combo->addItem(act.first, act.second);
    m_hotkeyActionCombos.insert(key, combo);
    m_lastHotkeyActions.insert(key, defaultHotkeyAction(key));
    connect(combo, QOverload<int>::of(&QComboBox::activated),
            this, [this, key](int) { applyHotkeyAction(key); });
    modeBtnForm->addRow(label, combo);
  }
  modeButtonLayout->addLayout(modeBtnForm);
  m_modeButtonStatusLabel = new QLabel("Waiting for daemon…");
  m_modeButtonStatusLabel->setObjectName("modeButtonStatusLabel");
  m_modeButtonStatusLabel->setTextFormat(Qt::PlainText);
  m_modeButtonStatusLabel->setWordWrap(true);
  modeButtonLayout->addWidget(m_modeButtonStatusLabel);
  experimentalLayout->addWidget(m_modeButtonCard);

  m_lightbarPowerLimitCard = FluentTheme::createCard();
  m_lightbarPowerLimitCard->setProperty("role", "lightbarPowerLimitCard");
  auto *lbPowerLayout = new QVBoxLayout(m_lightbarPowerLimitCard);
  lbPowerLayout->setContentsMargins(20, 18, 20, 18);
  lbPowerLayout->setSpacing(12);
  auto *lbPowerTitle = new QLabel("Lightbar Power Limit (ITE 048D:7001)");
  lbPowerTitle->setObjectName("cardTitle");
  lbPowerLayout->addWidget(lbPowerTitle);
  auto *lbPowerDesc = new QLabel(
      "Caps combined RGB power on white/multi-channel colors to prevent USB brownouts on ITE 8233 (39% = safe default, 100% = uncapped).");
  lbPowerDesc->setObjectName("muted");
  lbPowerDesc->setWordWrap(true);
  lbPowerLayout->addWidget(lbPowerDesc);
  auto *lbPowerRow = new QHBoxLayout();
  lbPowerRow->setSpacing(12);
  m_lightbarPowerLimitSlider = new QSlider(Qt::Horizontal);
  m_lightbarPowerLimitSlider->setObjectName("lightbarPowerLimitSlider");
  m_lightbarPowerLimitSlider->setRange(10, 100);
  m_lightbarPowerLimitSlider->setValue(m_lastLightbarPowerLimit);
  m_lightbarPowerLimitValueLabel = new QLabel(QStringLiteral("%1%").arg(m_lastLightbarPowerLimit));
  m_lightbarPowerLimitValueLabel->setMinimumWidth(42);
  lbPowerRow->addWidget(m_lightbarPowerLimitSlider, 1);
  lbPowerRow->addWidget(m_lightbarPowerLimitValueLabel);
  lbPowerLayout->addLayout(lbPowerRow);
  m_lightbarPowerLimitStatusLabel = new QLabel("Waiting for daemon…");
  m_lightbarPowerLimitStatusLabel->setObjectName("lightbarPowerLimitStatusLabel");
  m_lightbarPowerLimitStatusLabel->setTextFormat(Qt::PlainText);
  m_lightbarPowerLimitStatusLabel->setWordWrap(true);
  lbPowerLayout->addWidget(m_lightbarPowerLimitStatusLabel);
  connect(m_lightbarPowerLimitSlider, &QSlider::valueChanged, this, [this](int val) {
    if (m_lightbarPowerLimitValueLabel)
      m_lightbarPowerLimitValueLabel->setText(QStringLiteral("%1%").arg(val));
    if (m_lightbarPowerLimitSlider && !m_lightbarPowerLimitSlider->isSliderDown())
      applyLightbarPowerLimit(val);
  });
  connect(m_lightbarPowerLimitSlider, &QSlider::sliderReleased, this, [this]() {
    if (m_lightbarPowerLimitSlider)
      applyLightbarPowerLimit(m_lightbarPowerLimitSlider->value());
  });
  experimentalLayout->addWidget(m_lightbarPowerLimitCard);
  experimentalLayout->addStretch(1);
  experimentalScroll->setWidget(experimentalContent);
  m_experimentalPage = experimentalScroll;
  updateExperimentalLockState();
  m_tabs->addTab(m_experimentalPage, "Experimental");
  m_tabs->addTab(createAboutPage(this),"About");
  if(!m_waterCoolerSupported) {navigation->item(3)->setFlags(navigation->item(3)->flags() & ~Qt::ItemIsEnabled);navigation->item(3)->setToolTip("Water cooling is not supported by this device.");}
  navigation->setCurrentRow(0);
}

void MainWindow::setupLightingPage()
{
  auto *lightingPage = new QWidget( this );
  auto *lightingLayout = new QVBoxLayout( lightingPage );
  lightingLayout->setContentsMargins( 0, 0, 0, 0 );
  lightingLayout->setSpacing( 14 );

  auto *segRow = new QHBoxLayout();
  segRow->setContentsMargins( 0, 0, 0, 0 );
  auto *segBar = new QFrame( lightingPage );
  segBar->setObjectName( "lightingSegmentedBar" );
  auto *segLayout = new QHBoxLayout( segBar );
  segLayout->setContentsMargins( 4, 4, 4, 4 );
  segLayout->setSpacing( 4 );
  segRow->addWidget( segBar );
  segRow->addStretch( 1 );
  lightingLayout->addLayout( segRow );

  m_lightingTabs = new QTabWidget( lightingPage );
  m_lightingTabs->setObjectName( "lightingTabs" );
  m_lightingTabs->setTabsClosable( false );
  m_lightingTabs->setMovable( false );
  m_lightingTabs->tabBar()->hide();

  setupKeyboardBacklightPage();

  auto *lightbar = new LightbarTab( m_UccdClient.get(), m_lightingTabs );
  connect( lightbar, &LightbarTab::message, this,
           [this]( const QString &text ) { if ( !m_closing ) statusBar()->showMessage( text ); } );
  m_lightingTabs->addTab( lightbar, "Lightbar" );

  auto *logoTab = new LogoTab( m_UccdClient.get(), m_lightingTabs );
  connect( logoTab, &LogoTab::message, this,
           [this]( const QString &text ) { if ( !m_closing ) statusBar()->showMessage( text ); } );
  m_lightingTabs->addTab( logoTab, "Logo" );

  struct SegmentDef { QString label; QString iconKey; };
  const QVector<SegmentDef> segmentDefs = {
    { "Keyboard", "Keyboard" },
    { "Lightbar", "Lightbar" },
    { "Logo", "Logo" },
  };
  QVector<QPushButton *> segmentButtons;
  segmentButtons.reserve( segmentDefs.size() );
  for ( int i = 0; i < segmentDefs.size(); ++i )
  {
    auto *btn = new QPushButton( segmentDefs[i].label, segBar );
    btn->setObjectName( "lightingSegmentButton" );
    btn->setCheckable( true );
    btn->setCursor( Qt::PointingHandCursor );
    btn->setIconSize( QSize( 18, 18 ) );
    btn->setMinimumWidth( 116 );
    segLayout->addWidget( btn );
    segmentButtons.append( btn );
    connect( btn, &QPushButton::clicked, this, [this, i]() {
      if ( m_lightingTabs )
        m_lightingTabs->setCurrentIndex( i );
    } );
  }
  auto syncSegments = [segmentButtons, segmentDefs]( int activeIndex ) {
    const auto c = FluentTheme::colors();
    for ( int i = 0; i < segmentButtons.size(); ++i )
    {
      const bool active = ( i == activeIndex );
      const QSignalBlocker blocked( segmentButtons[i] );
      segmentButtons[i]->setChecked( active );
      segmentButtons[i]->setIcon( FluentTheme::icon( segmentDefs[i].iconKey, active ? c.accent : c.secondary ) );
    }
  };
  syncSegments( m_lightingTabs->currentIndex() );
  connect( FluentTheme::events(), &FluentTheme::ThemeEvents::changed, segBar, [this, syncSegments]() {
    if ( !m_closing && m_lightingTabs )
      syncSegments( m_lightingTabs->currentIndex() );
  } );
  connect( m_lightingTabs, &QTabWidget::currentChanged, this, [this, syncSegments]( int subIndex ) {
    syncSegments( subIndex );
    if ( m_tabs && m_tabs->currentIndex() == 4 && subIndex == 0 )
      refreshKeyboardLightingState();
  } );

  lightingLayout->addWidget( m_lightingTabs, 1 );
  m_tabs->addTab( lightingPage, "Lighting" );
}

void MainWindow::setupFanControlTab()
{
  m_fanControlTab = new FanControlTab( m_UccdClient.get(), m_profileManager.get(), m_waterCoolerSupported, this );
  connectFanControlTab();

  m_tabs->addTab( m_fanControlTab, "Profile Fan Control" );
}

void MainWindow::connectFanControlTab()
{
  connect( m_fanControlTab, &FanControlTab::fanProfileChanged,
           this, &MainWindow::onFanProfileChanged );
  connect( m_fanControlTab, &FanControlTab::pumpPointsChanged,
           this, &MainWindow::onPumpPointsChanged );
  connect( m_fanControlTab, &FanControlTab::applyRequested,
           this, &MainWindow::onApplyFanProfilesClicked );
  connect( m_fanControlTab, &FanControlTab::saveRequested,
           this, &MainWindow::onSaveFanProfilesClicked );
  connect( m_fanControlTab, &FanControlTab::copyRequested,
           this, &MainWindow::onCopyFanProfileClicked );

  // Bidirectional water-cooler enable checkbox sync
  // FanControlTab toggle -> D-Bus + sync dashboard checkbox
  connect( m_fanControlTab, &FanControlTab::waterCoolerEnableChanged,
           this, [this]( bool enabled ) {
             ++m_wcEnableReadGen;
             if ( m_dashboardTab )
               m_dashboardTab->setWaterCoolerEnabled( enabled );
           } );
  connect( m_fanControlTab, &FanControlTab::waterCoolerEnableBusyChanged,
           this, [this]( bool busy ) {
             ++m_wcEnableReadGen;
             if ( m_dashboardTab )
               m_dashboardTab->setWaterCoolerEnableBusy( busy );
           } );
  // DashboardTab toggle -> FanControlTab async handler (syncs back via waterCoolerEnableChanged)
  connect( m_dashboardTab, &DashboardTab::waterCoolerEnableChanged,
           this, [this]( bool enabled ) {
             ++m_wcEnableReadGen;
             m_fanControlTab->sendWaterCoolerEnable( enabled );
           } );
  connect( m_dashboardTab, &DashboardTab::waterCoolerEnableSynced,
           this, [this]( bool enabled ) {
             if ( m_fanControlTab && !m_fanControlTab->isWaterCoolerEnableBusy() )
             {
               ++m_wcEnableReadGen;
               m_fanControlTab->setWaterCoolerEnabled( enabled );
             }
           } );
  connect( m_fanControlTab, &FanControlTab::removeRequested,
           this, &MainWindow::onRemoveFanProfileClicked );

  // Sync fan profile rename from fan tab to profile page fan combo
  connect( m_fanControlTab, &FanControlTab::fanProfileRenamed,
           this, [this]( const QString &oldName, const QString &newName ) {
    if ( m_profileFanProfileCombo ) {
      if ( int idx = m_profileFanProfileCombo->findText( oldName ); idx != -1 )
        m_profileFanProfileCombo->setItemText( idx, newName );
    }
  } );
  connect( m_fanControlTab, &FanControlTab::renameBusyChanged,
           this, [this]( bool ) { updateButtonStates(); } );
}

void MainWindow::setupProfilesPage()
{
  QWidget *profilesWidget = new QWidget();
  QVBoxLayout *mainLayout = new QVBoxLayout( profilesWidget );
  mainLayout->setContentsMargins( 0, 0, 0, 0 );
  mainLayout->setSpacing(16);

  // Create scroll area for the profile content
  QScrollArea *scrollArea = new QScrollArea();
  scrollArea->setWidgetResizable( true );

  QWidget *scrollWidget = new QWidget();
  QVBoxLayout *scrollLayout = new QVBoxLayout( scrollWidget );
  scrollLayout->setContentsMargins( 20, 20, 20, 20 );
  scrollLayout->setSpacing( 15 );

  // Profile Selection ComboBox (in top layout)
  QHBoxLayout *selectLayout = new QHBoxLayout();

  m_profileCombo = FluentTheme::createSelector();
  m_profileCombo->setStyleSheet("QComboBox::down-arrow { image: none; }");
  m_profileCombo->setEditable( true );
  m_profileCombo->setInsertPolicy( QComboBox::NoInsert );
  // Don't populate here - will be done by onAllProfilesChanged signal
  m_profileCombo->setCurrentIndex( m_profileManager->activeProfileIndex() );
  m_selectedProfileIndex = m_profileManager->activeProfileIndex();
  m_applyButton = new QPushButton( "Apply" );
  m_applyButton->setMaximumWidth( 80 );

  m_saveButton = new QPushButton( "Save" );
  m_saveButton->setObjectName("saveProfile");
  m_saveButton->setProperty("primary",true);
  m_saveButton->setMaximumWidth( 80 );
  m_saveButton->setEnabled( false );

  m_copyProfileButton = new QPushButton( "Copy" );
  m_copyProfileButton->setMinimumWidth(80);

  m_removeProfileButton = new QPushButton( "Remove" );
  m_removeProfileButton->setMinimumWidth(90);

  selectLayout->setSpacing(8);
  auto *profileLabel=new QLabel("Profile");profileLabel->setObjectName("muted");
  selectLayout->addWidget(profileLabel);
  m_profileCombo->setSizeAdjustPolicy(QComboBox::AdjustToMinimumContentsLengthWithIcon);
  m_profileCombo->setMinimumContentsLength(10);
  m_profileCombo->setMinimumWidth(180);
  m_profileCombo->setMaximumWidth(360);
  selectLayout->addWidget(m_profileCombo,1);
  selectLayout->addStretch(1);
  selectLayout->addSpacing(8);
  selectLayout->addWidget( m_applyButton );
  selectLayout->addWidget( m_saveButton );
  selectLayout->addWidget( m_copyProfileButton );
  selectLayout->addWidget( m_removeProfileButton );
  mainLayout->addLayout( selectLayout );

  // Now use grid layout for the details
  scrollLayout->setContentsMargins(0,0,0,0);
  scrollLayout->setSpacing(16);
  scrollLayout->setSizeConstraint(QLayout::SetMinAndMaxSize);
  QGridLayout *detailsLayout = new QGridLayout();
  detailsLayout->setSpacing( 12 );
  detailsLayout->setColumnStretch( 0, 0 );  // Labels column - minimal width
  detailsLayout->setColumnStretch( 1, 1 );  // Controls column - expand

  int row = 0;

  // === DESCRIPTION ===
  QLabel *descLabel = new QLabel( "Description" );
  descLabel->setStyleSheet( "font-weight: bold;" );
  m_descriptionEdit = new QTextEdit();
  m_descriptionEdit->setPlainText( "Edit profile to change behaviour" );
  m_descriptionEdit->setMaximumHeight( 60 );
  detailsLayout->addWidget( descLabel, row, 0, Qt::AlignTop );
  detailsLayout->addWidget( m_descriptionEdit, row, 1 );
  row++;

  // === ACTIVATE PROFILE AUTOMATICALLY ON ===
  QLabel *autoActivateLabel = new QLabel( "Activate profile automatically on" );
  autoActivateLabel->setStyleSheet( "font-weight: bold;" );
  QHBoxLayout *buttonLayout = new QHBoxLayout();
  m_mainsButton = new QPushButton( "Mains" );
  m_mainsButton->setCheckable( true );
  m_typeCButton = new QPushButton("Type-C");
  m_typeCButton->setCheckable(true);
  m_typeCButton->setObjectName("typeCProfileAssignment");
  m_batteryButton = new QPushButton( "Battery" );
  m_batteryButton->setCheckable( true );
  m_waterCoolerButton = new QPushButton( "Water Cooler" );
  m_waterCoolerButton->setCheckable( true );
  m_mainsButton->setMaximumWidth( 100 );
  m_batteryButton->setMaximumWidth( 100 );
  m_waterCoolerButton->setMinimumWidth(120);
  buttonLayout->addWidget( m_mainsButton );
  buttonLayout->addWidget(m_typeCButton);
  buttonLayout->addWidget( m_batteryButton );
  buttonLayout->addWidget( m_waterCoolerButton );
  buttonLayout->addStretch();
  detailsLayout->addWidget( autoActivateLabel, row, 0, Qt::AlignTop );
  detailsLayout->addLayout( buttonLayout, row, 1 );
  row++;

  // Hide water cooler profile activation button if water cooler not supported
  if ( !m_waterCoolerSupported )
  {
    m_waterCoolerButton->setVisible( false );
  }

  // Add spacer/separator
  detailsLayout->addItem( new QSpacerItem( 0, 15 ), row, 0, 1, 2 );
  row++;

  // Add spacer before Display section
  detailsLayout->addItem( new QSpacerItem( 0, 10 ), row, 0, 1, 2 );
  row++;

  // === DISPLAY SECTION ===
  QLabel *displayHeader = new QLabel( "Display and Keyboard" );
  displayHeader->setStyleSheet( "font-weight: bold; font-size: 14px;" );
  detailsLayout->addWidget( displayHeader, row, 0, 1, 2 );
  row++;

  QLabel *keyboardProfileLabel = new QLabel( "Keyboard profile" );
  m_profileKeyboardProfileCombo = new QComboBox();
  m_profileKeyboardProfileCombo->setSizeAdjustPolicy( QComboBox::AdjustToMinimumContentsLengthWithIcon );
  m_profileKeyboardProfileCombo->setMinimumContentsLength( 10 );

  for ( const auto &v : m_profileManager->customKeyboardProfilesData() )
  {
    QJsonObject o = v.toObject();
    m_profileKeyboardProfileCombo->addItem( o["name"].toString(), o["id"].toString() );
  }

  detailsLayout->addWidget( keyboardProfileLabel, row, 0 );
  detailsLayout->addWidget( m_profileKeyboardProfileCombo, row, 1 );
  row++;

  QLabel *backlightLabel = new QLabel( "Backlight brightness" );
  QHBoxLayout *backlightLayout = new QHBoxLayout();
  m_brightnessSlider = new QSlider( Qt::Horizontal );
  m_brightnessSlider->setMinimum( 0 );
  m_brightnessSlider->setMaximum( 100 );
  m_brightnessSlider->setValue( 100 );
  m_brightnessValueLabel = new QLabel( "100%" );
  m_brightnessValueLabel->setMinimumWidth( 40 );
  backlightLayout->addWidget( m_brightnessSlider, 1 );
  backlightLayout->addWidget( m_brightnessValueLabel );
  detailsLayout->addWidget( backlightLabel, row, 0 );
  detailsLayout->addLayout( backlightLayout, row, 1 );
  row++;

  QLabel *setBrightnessLabel = new QLabel( "Set brightness on profile activation" );
  m_setBrightnessCheckBox = new QCheckBox();
  m_setBrightnessCheckBox->setChecked( false );
  detailsLayout->addWidget( setBrightnessLabel, row, 0 );
  detailsLayout->addWidget( m_setBrightnessCheckBox, row, 1, Qt::AlignLeft );
  row++;

  m_profileRefreshRate = new QComboBox();
  m_profileRefreshRate->setObjectName("profileRefreshRate");
  m_profileRefreshRate->setSizeAdjustPolicy( QComboBox::AdjustToMinimumContentsLengthWithIcon );
  m_profileRefreshRate->setMinimumContentsLength( 10 );
  rebuildRefreshRateCombo( 0 );
  m_profileRefreshRate->setToolTip("Applies automatically when this profile becomes active. Keeps the current resolution and uses only modes supported by the internal display.");
  detailsLayout->addWidget(new QLabel("Display refresh rate"), row, 0);
  detailsLayout->addWidget(m_profileRefreshRate, row, 1);
  row++;

  m_profileLidOffKbd = new QCheckBox("Turn off keyboard backlight when lid closes");
  m_profileLidOffKbd->setObjectName("turnOffKeyboardBacklightOnLidClose");
  m_profileLidOffKbd->setToolTip("Temporarily sets keyboard zones to brightness 0 while the lid is closed and restores them when reopened.");
  detailsLayout->addWidget(m_profileLidOffKbd, row, 0, 1, 2);
  row++;

  m_profileLidOffWcLed = new QCheckBox("Turn off water cooler LED when lid closes (if connected)");
  m_profileLidOffWcLed->setObjectName("turnOffWaterCoolerLedOnLidClose");
  m_profileLidOffWcLed->setToolTip("Turns off the external water cooler RGB LED while the lid is closed and restores it when reopened.");
  detailsLayout->addWidget(m_profileLidOffWcLed, row, 0, 1, 2);
  row++;

  m_profileLidCloseAction = new QComboBox();
  m_profileLidCloseAction->setObjectName("profileLidCloseAction");
  m_profileLidCloseAction->setSizeAdjustPolicy( QComboBox::AdjustToMinimumContentsLengthWithIcon );
  m_profileLidCloseAction->setMinimumContentsLength( 10 );
  m_profileLidCloseAction->addItem("Default (global)", QString());
  m_profileLidCloseAction->addItem("Turn off screen (keep running)", QStringLiteral("screen_off"));
  m_profileLidCloseAction->addItem("Ignore", QStringLiteral("ignore"));
  m_profileLidCloseAction->addItem("Suspend", QStringLiteral("suspend"));
  m_profileLidCloseAction->addItem("Hibernate", QStringLiteral("hibernate"));
  m_profileLidCloseAction->addItem("Power off", QStringLiteral("poweroff"));
  m_profileLidCloseAction->addItem("Lock screen", QStringLiteral("lock"));
  m_profileLidCloseAction->setToolTip("Overrides the global lid close behavior while this profile is active.");
  detailsLayout->addWidget(new QLabel("Lid close action"), row, 0);
  detailsLayout->addWidget(m_profileLidCloseAction, row, 1);
  row++;

  // Add spacer
  detailsLayout->addItem( new QSpacerItem( 0, 10 ), row, 0, 1, 2 );
  row++;

  // === FAN CONTROL SECTION ===
  QLabel *fanHeader = new QLabel( "Fan control" );
  fanHeader->setStyleSheet( "font-weight: bold; font-size: 14px;" );
  detailsLayout->addWidget( fanHeader, row, 0, 1, 2 );
  row++;

  QLabel *fanProfileLabel = new QLabel( "Fan profile" );
  m_profileFanProfileCombo = new QComboBox();
  m_profileFanProfileCombo->setSizeAdjustPolicy( QComboBox::AdjustToMinimumContentsLengthWithIcon );
  m_profileFanProfileCombo->setMinimumContentsLength( 10 );
  // Add built-in fan profiles from daemon (id + name)
  for ( const auto &v : m_profileManager->builtinFanProfilesData() )
  {
    if ( v.isObject() )
    {
      QJsonObject o = v.toObject();
      m_profileFanProfileCombo->addItem( o["name"].toString(), o["id"].toString() );
    }
  }
  // Append persisted custom fan profiles loaded from settings
  for ( const auto &v : m_profileManager->customFanProfilesData() )
  {
    if ( v.isObject() )
    {
      QJsonObject o = v.toObject();
      QString name = o["name"].toString();
      if ( m_profileFanProfileCombo->findData( o["id"].toString() ) == -1 )
        m_profileFanProfileCombo->addItem( name, o["id"].toString() );
    }
  }
  detailsLayout->addWidget( fanProfileLabel, row, 0 );
  detailsLayout->addWidget( m_profileFanProfileCombo, row, 1 );
  row++;

  QLabel *sameSpeedLabel = new QLabel( "Same fan speed for all fans" );
  detailsLayout->addWidget( sameSpeedLabel, row, 0 );
  // Reuse the shared checkbox created in the dashboard (create if not present)
  if ( !m_sameFanSpeedCheckBox ) {
    m_sameFanSpeedCheckBox = new QCheckBox();
    m_sameFanSpeedCheckBox->setChecked( true );
  }
  detailsLayout->addWidget( m_sameFanSpeedCheckBox, row, 1, Qt::AlignLeft );
  row++;

  m_autoWaterControlLabel = new QLabel( "Water cooler auto control" );
  m_autoWaterControlCheckBox = new QCheckBox();
  m_autoWaterControlCheckBox->setChecked( true );
  m_autoWaterControlCheckBox->setToolTip( tr( "When enabled the daemon will control the water cooler automatically" ) );
  detailsLayout->addWidget( m_autoWaterControlLabel, row, 0 );
  detailsLayout->addWidget( m_autoWaterControlCheckBox, row, 1, Qt::AlignLeft );
  row++;

  // Hide water cooler auto control if water cooler not supported
  if ( !m_waterCoolerSupported )
  {
    m_autoWaterControlLabel->setVisible( false );
    m_autoWaterControlCheckBox->setVisible( false );
  }

  // Add spacer
  detailsLayout->addItem( new QSpacerItem( 0, 10 ), row, 0, 1, 2 );
  row++;

  // === GPU POWER (cTGP) SECTION ===
  m_ctgpHeader = new QLabel( "GPU Power" );
  m_ctgpHeader->setStyleSheet( "font-weight: bold; font-size: 14px;" );
  detailsLayout->addWidget( m_ctgpHeader, row, 0, 1, 2 );
  row++;

  // cTGP slider widget (hidden when not supported)
  m_ctgpWidget = new QWidget();
  m_ctgpWidget->setObjectName("ctgpWidget");
  QHBoxLayout *ctgpLayout = new QHBoxLayout( m_ctgpWidget );
  ctgpLayout->setContentsMargins( 0, 0, 0, 0 );
  m_ctgpLabel = new QLabel( "Configurable TGP" );
  m_ctgpSlider = new QSlider( Qt::Horizontal );
  m_ctgpSlider->setObjectName("ctgpSlider");
  m_ctgpSlider->setMinimum( 0 );
  m_ctgpSlider->setMaximum( 175 );
  m_ctgpSlider->setValue( 0 );
  m_ctgpValueLabel = new QLabel( "0 W" );
  m_ctgpValueLabel->setMinimumWidth( 50 );
  ctgpLayout->addWidget( m_ctgpSlider, 1 );
  ctgpLayout->addWidget( m_ctgpValueLabel );
  detailsLayout->addWidget( m_ctgpLabel, row, 0 );
  detailsLayout->addWidget( m_ctgpWidget, row, 1 );
  row++;

  updateCtgpVisibility();

  // Add spacer
  detailsLayout->addItem( new QSpacerItem( 0, 10 ), row, 0, 1, 2 );
  row++;

  // === SYSTEM PERFORMANCE SECTION ===
  QLabel *sysHeader = new QLabel( "System performance" );
  sysHeader->setStyleSheet( "font-weight: bold; font-size: 14px;" );
  detailsLayout->addWidget( sysHeader, row, 0, 1, 2 );
  row++;

  QLabel *odmPowerHeader = new QLabel( "CPU power limit control" );
  detailsLayout->addWidget( odmPowerHeader, row, 0, 1, 2 );
  row++;

  // TDP Limit 1
  QLabel *tdp1Label = new QLabel( "Sustained TDP" );  // Sustained Power Limit
  QHBoxLayout *tdp1Layout = new QHBoxLayout();
  m_odmPowerLimit1Slider = new QSlider( Qt::Horizontal );
  m_odmPowerLimit1Slider->setMinimum( 0 );
  m_odmPowerLimit1Slider->setMaximum( 250 );  // Will be updated from hardware limits in loadProfileDetails
  m_odmPowerLimit1Slider->setValue( 0 );
  m_odmPowerLimit1Value = new QLabel( "0 W" );
  m_odmPowerLimit1Value->setMinimumWidth( 50 );
  tdp1Layout->addWidget( m_odmPowerLimit1Slider, 1 );
  tdp1Layout->addWidget( m_odmPowerLimit1Value );
  detailsLayout->addWidget( tdp1Label, row, 0 );
  detailsLayout->addLayout( tdp1Layout, row, 1 );
  row++;

  // TDP Limit 2
  QLabel *tdp2Label = new QLabel( "Boost TDP" );
  QHBoxLayout *tdp2Layout = new QHBoxLayout();
  m_odmPowerLimit2Slider = new QSlider( Qt::Horizontal );
  m_odmPowerLimit2Slider->setMinimum( 0 );
  m_odmPowerLimit2Slider->setMaximum( 250 );  // Will be updated from hardware limits in loadProfileDetails
  m_odmPowerLimit2Slider->setValue( 0 );
  m_odmPowerLimit2Value = new QLabel( "0 W" );
  m_odmPowerLimit2Value->setMinimumWidth( 50 );
  tdp2Layout->addWidget( m_odmPowerLimit2Slider, 1 );
  tdp2Layout->addWidget( m_odmPowerLimit2Value );
  detailsLayout->addWidget( tdp2Label, row, 0 );
  detailsLayout->addLayout( tdp2Layout, row, 1 );
  row++;

  // TDP Limit 3
  QLabel *tdp3Label = new QLabel( "Peak TDP" );
  QHBoxLayout *tdp3Layout = new QHBoxLayout();
  m_odmPowerLimit3Slider = new QSlider( Qt::Horizontal );
  m_odmPowerLimit3Slider->setMinimum( 0 );
  m_odmPowerLimit3Slider->setMaximum( 250 );  // Will be updated from hardware limits in loadProfileDetails
  m_odmPowerLimit3Slider->setValue( 0 );
  m_odmPowerLimit3Value = new QLabel( "0 W" );
  m_odmPowerLimit3Value->setMinimumWidth( 50 );
  tdp3Layout->addWidget( m_odmPowerLimit3Slider, 1 );
  tdp3Layout->addWidget( m_odmPowerLimit3Value );
  detailsLayout->addWidget( tdp3Label, row, 0 );
  detailsLayout->addLayout( tdp3Layout, row, 1 );
  row++;

  // Add spacer
  detailsLayout->addItem( new QSpacerItem( 0, 5 ), row, 0, 1, 2 );
  row++;

  QLabel *cpuFreqHeader = new QLabel( "CPU frequency control" );
  detailsLayout->addWidget( cpuFreqHeader, row, 0, 1, 2 );
  row++;

  QLabel *coresLabel = new QLabel( "Number of logical cores" );
  QHBoxLayout *coresLayout = new QHBoxLayout();
  const int nCores = std::max( 1, QThread::idealThreadCount() ); // Refined asynchronously from GetCpuCoreCount in fetchStartupCapabilities() (#71).
  m_cpuCoresSlider = new QSlider( Qt::Horizontal );
  m_cpuCoresSlider->setMinimum( 1 );
  m_cpuCoresSlider->setMaximum( nCores > 0 ? nCores : 1 );
  m_cpuCoresSlider->setValue( nCores > 0 ? nCores : 1 );
  m_cpuCoresValue = new QLabel( QString::number( nCores > 0 ? nCores : 1 ) );
  m_cpuCoresValue->setMinimumWidth( 35 );
  coresLayout->addWidget( m_cpuCoresSlider, 1 );
  coresLayout->addWidget( m_cpuCoresValue );
  detailsLayout->addWidget( coresLabel, row, 0 );
  detailsLayout->addLayout( coresLayout, row, 1 );
  row++;
  m_cpuCoreSelection=new CpuCoreSelectionWidget;
  detailsLayout->addWidget(new QLabel("CPU selection"),row,0,Qt::AlignTop);
  detailsLayout->addWidget(m_cpuCoreSelection,row,1);
  row++;

  QLabel *maxPerfLabel = new QLabel( "CPU Governor" );
  m_governorCombo = new QComboBox();
  m_governorCombo->setObjectName( QStringLiteral( "cpuGovernor" ) );
  m_governorCombo->setSizeAdjustPolicy( QComboBox::AdjustToMinimumContentsLengthWithIcon );
  m_governorCombo->setMinimumContentsLength( 10 );
  m_governorCombo->setMinimumWidth( 160 );
  detailsLayout->addWidget( maxPerfLabel, row, 0 );
  detailsLayout->addWidget( m_governorCombo, row, 1, Qt::AlignLeft );
  row++;

  QLabel *eppLabel = new QLabel( "Energy Performance Preference" );
  m_eppCombo = new QComboBox();
  m_eppCombo->setObjectName( QStringLiteral( "cpuEpp" ) );
  m_eppCombo->setSizeAdjustPolicy( QComboBox::AdjustToMinimumContentsLengthWithIcon );
  m_eppCombo->setMinimumContentsLength( 10 );
  m_eppCombo->setMinimumWidth( 180 );
  detailsLayout->addWidget( eppLabel, row, 0 );
  detailsLayout->addWidget( m_eppCombo, row, 1, Qt::AlignLeft );
  row++;

  QLabel *minFreqLabel = new QLabel( "Minimum frequency" );
  QHBoxLayout *minFreqLayout = new QHBoxLayout();
  m_minFrequencySlider = new QSlider( Qt::Horizontal );
  m_minFrequencySlider->setSingleStep( 100000 ); // 100 MHz steps (in kHz)

  // Use cached/default frequency limits immediately; fetchStartupCapabilities() updates them via readUccdBatch.
  const int minFreqKHz = m_cpuMinFreqKHz;
  const int maxFreqKHz = m_cpuMaxFreqKHz;
  m_minFrequencySlider->setMinimum( minFreqKHz );
  m_minFrequencySlider->setMaximum( maxFreqKHz );
  m_minFrequencySlider->setValue( minFreqKHz );

  m_minFrequencyValue = new QLabel();
  m_minFrequencyValue->setMinimumWidth( 60 );
  m_minFrequencyValue->setText( formatFreqGHz( minFreqKHz ) );

  minFreqLayout->addWidget( m_minFrequencySlider, 1 );
  minFreqLayout->addWidget( m_minFrequencyValue );
  detailsLayout->addWidget( minFreqLabel, row, 0 );
  detailsLayout->addLayout( minFreqLayout, row, 1 );
  row++;

  QLabel *maxFreqLabel = new QLabel( "Maximum frequency" );
  QHBoxLayout *maxFreqLayout = new QHBoxLayout();
  m_maxFrequencySlider = new QSlider( Qt::Horizontal );
  m_maxFrequencySlider->setSingleStep( 100000 ); // 100 MHz steps (in kHz)
  m_maxFrequencySlider->setMinimum( minFreqKHz );
  m_maxFrequencySlider->setMaximum( maxFreqKHz );
  m_maxFrequencySlider->setValue( maxFreqKHz );

  m_maxFrequencyValue = new QLabel();
  m_maxFrequencyValue->setMinimumWidth( 60 );
  m_maxFrequencyValue->setText( formatFreqGHz( maxFreqKHz ) );
  maxFreqLayout->addWidget( m_maxFrequencySlider, 1 );
  maxFreqLayout->addWidget( m_maxFrequencyValue );
  detailsLayout->addWidget( maxFreqLabel, row, 0 );
  detailsLayout->addLayout( maxFreqLayout, row, 1 );
  row++;

  m_hwpDynamicBoostLabel = new QLabel( "HWP Dynamic Boost" );
  m_hwpDynamicBoostCheckBox = new QCheckBox( "Enable" );
  m_hwpDynamicBoostLabel->setVisible( m_hwpDynamicBoostSupported );
  m_hwpDynamicBoostCheckBox->setVisible( m_hwpDynamicBoostSupported );
  detailsLayout->addWidget( m_hwpDynamicBoostLabel, row, 0 );
  detailsLayout->addWidget( m_hwpDynamicBoostCheckBox, row, 1, Qt::AlignLeft );
  row++;

  m_cpuMaxTempLabel = new QLabel( "Max CPU temperature (TCC)" );
  m_cpuMaxTempRow = new QWidget();
  m_cpuMaxTempRow->setObjectName( "cpuMaxTempRow" );
  auto *tccLayout = new QHBoxLayout( m_cpuMaxTempRow );
  tccLayout->setContentsMargins( 0, 0, 0, 0 );
  m_cpuMaxTempCheckBox = new QCheckBox( "Limit" );
  m_cpuMaxTempCheckBox->setObjectName( "cpuMaxTempCheckBox" );
  m_cpuMaxTempCheckBox->setToolTip(
    "Set a custom CPU thermal throttle target (TCC). Leave unchecked to keep the firmware default." );
  m_cpuMaxTempSlider = new QSlider( Qt::Horizontal );
  m_cpuMaxTempSlider->setObjectName( "cpuMaxTempSlider" );
  m_cpuMaxTempSlider->setMinimum( m_tccMinC );
  m_cpuMaxTempSlider->setMaximum( m_tccMaxC );
  m_cpuMaxTempSlider->setValue( m_tccMaxC );
  m_cpuMaxTempSlider->setEnabled( false );
  m_cpuMaxTempValue = new QLabel( "Default" );
  m_cpuMaxTempValue->setObjectName( "cpuMaxTempValue" );
  m_cpuMaxTempValue->setMinimumWidth( 60 );
  tccLayout->addWidget( m_cpuMaxTempCheckBox );
  tccLayout->addWidget( m_cpuMaxTempSlider, 1 );
  tccLayout->addWidget( m_cpuMaxTempValue );
  FluentTheme::styleSliderRow( tccLayout, m_cpuMaxTempValue );
  m_cpuMaxTempLabel->setVisible( m_tccSupported );
  m_cpuMaxTempRow->setVisible( m_tccSupported );
  detailsLayout->addWidget( m_cpuMaxTempLabel, row, 0 );
  detailsLayout->addWidget( m_cpuMaxTempRow, row, 1 );
  row++;

  // Add spacer
  detailsLayout->addItem( new QSpacerItem( 0, 10 ), row, 0, 1, 2 );
  row++;

  detailsLayout->addItem( new QSpacerItem( 0, 20, QSizePolicy::Minimum, QSizePolicy::Expanding ), row, 0, 1, 2 );

  for (auto row : {std::pair<QHBoxLayout *,QLabel *>{backlightLayout,m_brightnessValueLabel},
                   {ctgpLayout,m_ctgpValueLabel},{tdp1Layout,m_odmPowerLimit1Value},
                   {tdp2Layout,m_odmPowerLimit2Value},{tdp3Layout,m_odmPowerLimit3Value},
                   {coresLayout,m_cpuCoresValue},{minFreqLayout,m_minFrequencyValue},
                   {maxFreqLayout,m_maxFrequencyValue}})
    FluentTheme::styleSliderRow(row.first,row.second);
  odmPowerHeader->setObjectName("subheading");
  cpuFreqHeader->setObjectName("subheading");

  // Preserve the original controls and connections, regroup their grid items into cards.
  struct Section { QString name; QFrame *card; QGridLayout *grid; int firstRow; };
  QVector<Section> sections;
  auto startSection=[&](const QString &name,int firstRow){
    auto *card=FluentTheme::createCard();auto *grid=new QGridLayout(card);grid->setContentsMargins(24,24,24,24);grid->setHorizontalSpacing(24);grid->setVerticalSpacing(16);grid->setColumnStretch(1,1);
    sections.append({name,card,grid,firstRow});
  };
  startSection("Profile",0);
  const QStringList sectionNames={"Charging","Display and Keyboard","Fan control","GPU Power","System performance"};
  while(detailsLayout->count()) {
    int r,c,rs,cs;detailsLayout->getItemPosition(0,&r,&c,&rs,&cs);
    auto *item=detailsLayout->takeAt(0);
    if(auto *label=qobject_cast<QLabel*>(item->widget());label && sectionNames.contains(label->text()) && cs==2) {
      startSection(label->text(),r);label->setStyleSheet(QString());label->setObjectName("cardTitle");
    }
    if(item->spacerItem()) {delete item;continue;}
    auto &section=sections.last();
    if(auto *widget=item->widget()){
      if (auto *label=qobject_cast<QLabel *>(widget); label && c==0 && cs==1) label->setWordWrap(true);
      section.grid->addWidget(widget,r-section.firstRow,c,rs,cs,item->alignment());delete item;
      if(widget==m_cpuCoreSelection) {
        section.grid->setSizeConstraint(QLayout::SetMinimumSize);
        const int coreRow=r-section.firstRow;
        auto* grid=section.grid;
        grid->setRowMinimumHeight(coreRow,m_cpuCoreSelection->minimumHeight());
        connect(m_cpuCoreSelection,&CpuCoreSelectionWidget::contentHeightChanged,grid,[grid,coreRow](int height){grid->setRowMinimumHeight(coreRow,height);});
      }
    }
    else if(auto *childLayout=item->layout()){childLayout->setParent(nullptr);section.grid->addLayout(childLayout,r-section.firstRow,c,rs,cs);}
    else {delete item;}
  }
  delete detailsLayout;
  for (auto &section : sections) FluentTheme::collapseWhenEmpty(section.card);
  m_profileCombo->setAccessibleName("Profile name");
  m_profileCombo->setObjectName("profileName");m_profileCombo->setMinimumHeight(36);
  // Follow the reference's emphasis: activation/name, power, cooling, display/lighting.
  for(const auto &name:QStringList{"Profile","System performance","GPU Power","Fan control","Display and Keyboard"})
    for(auto &section:sections) if(section.name==name) scrollLayout->addWidget(section.card);
  scrollLayout->addStretch();

  scrollArea->setWidget( scrollWidget );
  mainLayout->addWidget(scrollArea,1);

  m_tabs->addTab( profilesWidget, "Profiles" );
}

void MainWindow::connectSignals()
{
  connect(m_cpuCoreSelection,&CpuCoreSelectionWidget::selectionChanged,this,[this]{
    if(m_cpuCoreSelection->individual()) {
      QJsonObject cpu;m_cpuCoreSelection->writeProfile(cpu);
      const QSignalBlocker coresBlocker(m_cpuCoresSlider);
      m_cpuCoresSlider->setValue(cpu["onlineCores"].toInt());
      onCpuCoresChanged(m_cpuCoresSlider->value());
    }
    markChanged();m_cpuCoresSlider->setEnabled(m_profileManager->isCustomProfile(m_profileCombo->currentData().toString()) && !readOnlyPreview && !m_cpuCoreSelection->individual());
  });
  // Profile page connections

  connect( m_profileManager.get(), &ProfileManager::allProfilesChanged,
           this, [this]() {
    if ( m_closing || m_initializing ) return;
    onAllProfilesChanged();
  } );

  const auto manualCoolerChanged = [this](bool automatic, const QString &message) {
    if ( m_closing ) return;
    ++m_wcAutoControlReadGen;
    if (m_fanControlTab)
      m_fanControlTab->setWaterCoolerAutoControl(automatic);
    if (m_currentLoadedProfile == m_profileManager->activeProfileId()) {
      const QSignalBlocker blocker(m_autoWaterControlCheckBox);
      m_autoWaterControlCheckBox->setChecked(automatic);
    }
    statusBar()->showMessage(message,5000);
  };
  connect(m_dashboardTab, &DashboardTab::waterCoolerManualChanged, this, manualCoolerChanged);
  connect(m_fanControlTab, &FanControlTab::waterCoolerManualChanged, this, manualCoolerChanged);

  connect( m_profileManager.get(), &ProfileManager::activeProfileIndexChanged,
           this, &MainWindow::onActiveProfileIndexChanged );

  connect( m_profileManager.get(), &ProfileManager::activeProfileChanged,
           this, [this]() {
    if ( m_closing || m_initializing || m_profileChanged || m_saveOp.busy ) return;  // defer to init or preserve in-progress edits
    qDebug() << "activeProfileChanged signal received, updating UI";
    const QString activeId = m_profileManager->activeProfileId();
    if ( m_profileCombo && !activeId.isEmpty() )
    {
      const int idx = m_profileCombo->findData( activeId );
      if ( idx >= 0 )
      {
        if ( m_profileCombo->currentIndex() != idx )
        {
          m_profileCombo->blockSignals( true );
          m_profileCombo->setCurrentIndex( idx );
          m_profileCombo->blockSignals( false );
        }
        m_selectedProfileIndex = idx;
      }
    }
    loadProfileDetails( activeId );
    updateButtonStates();
    if ( !activeId.isEmpty() )
    {
      const QString liveKbId = m_profileManager->activeKeyboardProfileId();
      const QString liveFpId = m_profileManager->activeFanProfileId();
      const QString currentKbId = m_keyboardProfileCombo ? m_keyboardProfileCombo->currentData().toString() : QString();
      const QString profileKbId = m_profileKeyboardProfileCombo ? m_profileKeyboardProfileCombo->currentData().toString() : QString();
      if ( !liveKbId.isEmpty() && ( liveKbId != currentKbId || liveKbId != profileKbId ) )
        updateKeyboardEditorFromProfile( liveKbId );
      const QString profileFpId = m_profileFanProfileCombo ? m_profileFanProfileCombo->currentData().toString() : QString();
      if ( !liveFpId.isEmpty() && ( liveFpId != m_currentFanProfile || liveFpId != profileFpId ) )
        updateFanEditorFromProfile( liveFpId );
    }
  } );

  connect( m_profileManager.get(), &ProfileManager::customKeyboardProfilesChanged,
           this, &MainWindow::onCustomKeyboardProfilesChanged );

  // Sub-profile sync: when a remote client (e.g. tray) changes the
  // keyboard or fan profile, update the combo boxes and editors without
  // writing back to hardware (the hardware already has the new state).
  connect( m_profileManager.get(), &ProfileManager::activeKeyboardProfileChanged,
           this, [this]( const QString &kbId ) {
    if ( m_closing || m_initializing ) return;
    updateKeyboardEditorFromProfile( kbId );
  } );
  connect( m_profileManager.get(), &ProfileManager::activeFanProfileChanged,
           this, [this]( const QString &fpId ) {
    if ( m_closing || m_initializing ) return;
    updateFanEditorFromProfile( fpId );
  } );
  connect( m_profileManager.get(), &ProfileManager::refreshCompleted,
           this, [this]() {
    if ( m_initializing || m_closing || !m_UccdClient || !m_UccdClient->isConnected() )
      return;
    syncKeyboardVisualizerLayout();
    updateConnectionStatusLabel();
    const bool willReloadProfile = !m_currentLoadedProfile.isEmpty() && !m_profileChanged && !m_saveOp.busy;
    reloadFanProfiles( !willReloadProfile );
    if ( willReloadProfile )
    {
      loadProfileDetails( m_currentLoadedProfile );
      if ( m_currentLoadedProfile == m_profileManager->activeProfileId() )
      {
        const QString liveKbId = m_profileManager->activeKeyboardProfileId();
        const QString liveFpId = m_profileManager->activeFanProfileId();
        const QString currentKbId = m_keyboardProfileCombo ? m_keyboardProfileCombo->currentData().toString() : QString();
        const QString profileKbId = m_profileKeyboardProfileCombo ? m_profileKeyboardProfileCombo->currentData().toString() : QString();
        if ( !liveKbId.isEmpty() && ( liveKbId != currentKbId || liveKbId != profileKbId ) )
          updateKeyboardEditorFromProfile( liveKbId );
        const QString profileFpId = m_profileFanProfileCombo ? m_profileFanProfileCombo->currentData().toString() : QString();
        if ( !liveFpId.isEmpty() && ( liveFpId != m_currentFanProfile || liveFpId != profileFpId ) )
          updateFanEditorFromProfile( liveFpId );
      }
    }
    if ( !isFanMutationBusy() && !m_fanApplyOp.busy
         && m_currentFanProfile.isEmpty()
         && m_fanControlTab
         && m_fanControlTab->fanProfileCombo()
         && m_fanControlTab->fanProfileCombo()->count() > 0 )
      m_currentFanProfile = m_fanControlTab->fanProfileCombo()->currentData().toString();
    updateButtonStates();
  } );

  connect( m_profileCombo, QOverload< int >::of( &QComboBox::currentIndexChanged ),
           this, &MainWindow::onProfileIndexChanged );

  // Display controls

  connect( m_brightnessSlider, &QSlider::valueChanged,
           this, &MainWindow::onBrightnessSliderChanged );

  // ODM Power Limit controls

  connect( m_odmPowerLimit1Slider, &QSlider::valueChanged,
           this, &MainWindow::onODMPowerLimit1Changed );

  connect( m_odmPowerLimit2Slider, &QSlider::valueChanged,
           this, &MainWindow::onODMPowerLimit2Changed );

  connect( m_odmPowerLimit3Slider, &QSlider::valueChanged,
           this, &MainWindow::onODMPowerLimit3Changed );

  // CPU frequency controls

  connect( m_cpuCoresSlider, &QSlider::valueChanged,
           this, &MainWindow::onCpuCoresChanged );

  connect( m_maxFrequencySlider, &QSlider::valueChanged,
           this, &MainWindow::onMaxFrequencyChanged );

  connect( m_minFrequencySlider, &QSlider::valueChanged,
           this, [this]( int value ) {
    m_minFrequencyValue->setText( formatFreqGHz( value ) );
  } );

  // Enforce min <= max for frequency sliders without re-entrant signal cascades
  connect( m_minFrequencySlider, &QSlider::valueChanged,
           this, [this]( int value ) {
    if ( value > m_maxFrequencySlider->value() )
    {
      const QSignalBlocker maxBlocker( m_maxFrequencySlider );
      m_maxFrequencySlider->setValue( value );
      onMaxFrequencyChanged( m_maxFrequencySlider->value() );
    }
  } );

  connect( m_maxFrequencySlider, &QSlider::valueChanged,
           this, [this]( int value ) {
    if ( value < m_minFrequencySlider->value() )
    {
      const QSignalBlocker minBlocker( m_minFrequencySlider );
      m_minFrequencySlider->setValue( value );
      if ( m_minFrequencyValue )
        m_minFrequencyValue->setText( formatFreqGHz( m_minFrequencySlider->value() ) );
    }
  } );

  // Enforce TDP prefix consistency (non-zero prefix only) and ordering
  // (sustained <= boost <= peak) without re-entrant signal cascades
  connect( m_odmPowerLimit1Slider, &QSlider::valueChanged,
           this, [this]( int value ) {
    if ( value <= 0 )
    {
      if ( m_odmPowerLimit2Slider->value() != 0 )
      {
        const QSignalBlocker tdp2Blocker( m_odmPowerLimit2Slider );
        m_odmPowerLimit2Slider->setValue( 0 );
        onODMPowerLimit2Changed( m_odmPowerLimit2Slider->value() );
      }
      if ( m_odmPowerLimit3Slider->value() != 0 )
      {
        const QSignalBlocker tdp3Blocker( m_odmPowerLimit3Slider );
        m_odmPowerLimit3Slider->setValue( 0 );
        onODMPowerLimit3Changed( m_odmPowerLimit3Slider->value() );
      }
      return;
    }
    if ( m_odmPowerLimit2Slider->value() > 0 && value > m_odmPowerLimit2Slider->value() )
    {
      const QSignalBlocker tdp2Blocker( m_odmPowerLimit2Slider );
      m_odmPowerLimit2Slider->setValue( value );
      onODMPowerLimit2Changed( m_odmPowerLimit2Slider->value() );
    }
    if ( m_odmPowerLimit3Slider->value() > 0 && value > m_odmPowerLimit3Slider->value() )
    {
      const QSignalBlocker tdp3Blocker( m_odmPowerLimit3Slider );
      m_odmPowerLimit3Slider->setValue( value );
      onODMPowerLimit3Changed( m_odmPowerLimit3Slider->value() );
    }
  } );

  connect( m_odmPowerLimit2Slider, &QSlider::valueChanged,
           this, [this]( int value ) {
    if ( value <= 0 )
    {
      if ( m_odmPowerLimit3Slider->value() != 0 )
      {
        const QSignalBlocker tdp3Blocker( m_odmPowerLimit3Slider );
        m_odmPowerLimit3Slider->setValue( 0 );
        onODMPowerLimit3Changed( m_odmPowerLimit3Slider->value() );
      }
      return;
    }
    if ( m_odmPowerLimit1Slider->value() <= 0 || value < m_odmPowerLimit1Slider->value() )
    {
      const QSignalBlocker tdp1Blocker( m_odmPowerLimit1Slider );
      m_odmPowerLimit1Slider->setValue( std::min( value, m_odmPowerLimit1Slider->maximum() ) );
      onODMPowerLimit1Changed( m_odmPowerLimit1Slider->value() );
    }
    if ( m_odmPowerLimit3Slider->value() > 0 && value > m_odmPowerLimit3Slider->value() )
    {
      const QSignalBlocker tdp3Blocker( m_odmPowerLimit3Slider );
      m_odmPowerLimit3Slider->setValue( value );
      onODMPowerLimit3Changed( m_odmPowerLimit3Slider->value() );
    }
  } );

  connect( m_odmPowerLimit3Slider, &QSlider::valueChanged,
           this, [this]( int value ) {
    if ( value <= 0 )
      return;
    if ( m_odmPowerLimit2Slider->value() <= 0 || value < m_odmPowerLimit2Slider->value() )
    {
      const QSignalBlocker tdp2Blocker( m_odmPowerLimit2Slider );
      m_odmPowerLimit2Slider->setValue( std::min( value, m_odmPowerLimit2Slider->maximum() ) );
      onODMPowerLimit2Changed( m_odmPowerLimit2Slider->value() );
    }
    const int targetPl1 = std::min( value, m_odmPowerLimit2Slider->value() );
    if ( m_odmPowerLimit1Slider->value() <= 0 || targetPl1 < m_odmPowerLimit1Slider->value() )
    {
      const QSignalBlocker tdp1Blocker( m_odmPowerLimit1Slider );
      m_odmPowerLimit1Slider->setValue( std::min( targetPl1, m_odmPowerLimit1Slider->maximum() ) );
      onODMPowerLimit1Changed( m_odmPowerLimit1Slider->value() );
    }
  } );

  // Apply and Save buttons

  connect( m_applyButton, &QPushButton::clicked,
           this, &MainWindow::onApplyClicked );

  connect( m_saveButton, &QPushButton::clicked,
           this, &MainWindow::onSaveClicked );

  connect( m_copyProfileButton, &QPushButton::clicked,
           this, &MainWindow::onCopyProfileClicked );

  connect( m_removeProfileButton, &QPushButton::clicked,
           this, &MainWindow::onRemoveProfileClicked );

  // Connect all profile controls to mark changes

  connect( m_descriptionEdit, &QTextEdit::textChanged,
           this, &MainWindow::markChanged );

  // Profile combo rename handling
  connect( m_profileCombo->lineEdit(), &QLineEdit::editingFinished,
           this, &MainWindow::onProfileComboRenamed );

  connect( m_setBrightnessCheckBox, &QCheckBox::toggled,
           this, &MainWindow::markChanged );
  connect(m_profileRefreshRate, &QComboBox::currentIndexChanged, this, &MainWindow::markChanged);
  if ( m_profileLidOffKbd )
    connect( m_profileLidOffKbd, &QCheckBox::toggled, this, &MainWindow::markChanged );
  if ( m_profileLidOffWcLed )
    connect( m_profileLidOffWcLed, &QCheckBox::toggled, this, &MainWindow::markChanged );
  if ( m_profileLidCloseAction )
    connect( m_profileLidCloseAction, &QComboBox::currentIndexChanged, this, &MainWindow::markChanged );

  connect( m_brightnessSlider, &QSlider::valueChanged,
           this, [this]() { markChanged(); } );

  connect( m_profileFanProfileCombo, QOverload< int >::of( &QComboBox::currentIndexChanged ),
           this, [this](int index) {
             markChanged();
             if ( isFanMutationBusy() || m_fanApplyOp.busy )
               return;
             const QString fpId = m_profileFanProfileCombo->itemData(index).toString();
             // Update fan profile tab to match profile tab selection when visible in current filter
             m_fanControlTab->fanProfileCombo()->blockSignals(true);
             const int tabIdx = m_fanControlTab->fanProfileCombo()->findData(fpId);
             if (tabIdx >= 0)
               m_fanControlTab->fanProfileCombo()->setCurrentIndex(tabIdx);
             m_fanControlTab->fanProfileCombo()->blockSignals(false);
             // Load the fan curves only when the profile is visible in the active FanControlTab view
             if (tabIdx >= 0)
               onFanProfileChanged(fpId);
           } );

  if ( m_sameFanSpeedCheckBox )
    connect( m_sameFanSpeedCheckBox, &QCheckBox::toggled,
             this, &MainWindow::markChanged );

  connect( m_autoWaterControlCheckBox, &QCheckBox::toggled,
           this, &MainWindow::markChanged );

  connect( m_cpuCoresSlider, &QSlider::valueChanged,
           this, [this]() { markChanged(); } );

  connect( m_governorCombo, QOverload<int>::of(&QComboBox::currentIndexChanged),
           this, &MainWindow::markChanged );

  connect( m_eppCombo, QOverload<int>::of(&QComboBox::currentIndexChanged),
           this, &MainWindow::markChanged );

  if ( m_hwpDynamicBoostCheckBox )
    connect( m_hwpDynamicBoostCheckBox, &QCheckBox::toggled,
             this, [this]() { markChanged(); } );

  if ( m_cpuMaxTempCheckBox && m_cpuMaxTempSlider )
  {
    connect( m_cpuMaxTempCheckBox, &QCheckBox::toggled,
             this, [this]( bool checked ) {
               const bool isCustom = m_profileManager && !m_currentLoadedProfile.isEmpty()
                                     && m_profileManager->isCustomProfile( m_currentLoadedProfile );
               m_cpuMaxTempSlider->setEnabled( isCustom && !readOnlyPreview && m_tccSupported && checked );
               onCpuMaxTempChanged( m_cpuMaxTempSlider->value() );
               markChanged();
             } );
    connect( m_cpuMaxTempSlider, &QSlider::valueChanged,
             this, &MainWindow::onCpuMaxTempChanged );
    connect( m_cpuMaxTempSlider, &QSlider::valueChanged,
             this, [this]() { markChanged(); } );
  }

  connect( m_minFrequencySlider, &QSlider::valueChanged,
           this, [this]() { markChanged(); } );

  connect( m_maxFrequencySlider, &QSlider::valueChanged,
           this, [this]() { markChanged(); } );

  connect( m_odmPowerLimit1Slider, &QSlider::valueChanged,
           this, [this]() { markChanged(); } );

  connect( m_odmPowerLimit2Slider, &QSlider::valueChanged,
           this, [this]() { markChanged(); } );

  connect( m_odmPowerLimit3Slider, &QSlider::valueChanged,
           this, [this]() { markChanged(); } );

  // cTGP slider connection
  if ( m_ctgpSlider )
  {
    connect( m_ctgpSlider, &QSlider::valueChanged,
             this, &MainWindow::onCtgpSliderChanged );
    connect( m_ctgpSlider, &QSlider::valueChanged,
             this, [this]() { markChanged(); } );
  }

  connect( m_profileKeyboardProfileCombo, QOverload< int >::of( &QComboBox::currentIndexChanged ),
           this, [this](int index) {
             markChanged();
             // Keep the keyboard tab combo in sync by profile ID (not raw index),
             // without applying to hardware until the profile is saved/applied.
             // Do not clobber the active keyboard selection while edits are dirty or in flight.
             if ( m_keyboardProfileDirty || m_keyboardMutationOp.busy )
               return;
             const QString selectedId = m_profileKeyboardProfileCombo->itemData(index).toString();
             if (!selectedId.isEmpty())
               selectComboByData(m_keyboardProfileCombo, selectedId);
           } );


  // Mains/Battery/Water Cooler activation buttons
  connect(m_typeCButton, &QPushButton::toggled, this, &MainWindow::markChanged);
  connect( m_mainsButton, &QPushButton::toggled,
           this, &MainWindow::markChanged );

  connect( m_batteryButton, &QPushButton::toggled,
           this, &MainWindow::markChanged );

  connect( m_waterCoolerButton, &QPushButton::toggled,
           this, &MainWindow::markChanged );

  // Error handling

  connect( m_profileManager.get(), QOverload< const QString & >::of( &ProfileManager::error ),
           this, [this]( const QString &msg ) {
    statusBar()->showMessage( "Error: " + msg );
    updateButtonStates();
  } );

  // React to DBus client connection status so we can (re)load built-in fan profiles
  connect( m_UccdClient.get(), &UccdClient::connectionStatusChanged,
           this, &MainWindow::onUccdConnectionChanged );

  // Update connection status label when active profile changes (including unapplied/renamed profiles)
  connect( m_profileManager.get(), &ProfileManager::activeProfileIndexChanged,
           this, &MainWindow::updateConnectionStatusLabel );
  connect( m_profileManager.get(), &ProfileManager::activeProfileChanged,
           this, &MainWindow::updateConnectionStatusLabel );
  connect( m_profileManager.get(), &ProfileManager::allProfilesChanged,
           this, &MainWindow::updateConnectionStatusLabel );

  connectKeyboardBacklightPageWidgets();

  // Sync profile page keyboard combo (profiles may have been added before
  // the customKeyboardProfilesChanged signal was connected)
  onCustomKeyboardProfilesChanged();

  // Live crosshair tracking on fan curve editors (once per telemetry tick)
  connect( m_systemMonitor.get(), &SystemMonitor::metricsUpdated,              this, &MainWindow::updateFanCrosshairs );
}

void MainWindow::populateGovernorCombo()
{
  if ( !m_governorCombo || !m_UccdClient || !m_UccdClient->isConnected() )
    return;

  const quint64 gen = ++m_governorReadGen;
  readUccdAsync( this, QStringLiteral( "GetAvailableGovernors" ), {},
    [this, gen]( std::optional< QVariant > val ) {
      if ( m_closing || gen != m_governorReadGen || !m_governorCombo || !val )
        return;
      const QJsonDocument doc = QJsonDocument::fromJson( val->toString().toUtf8() );
      if ( !doc.isArray() )
        return;
      QString previous = m_governorCombo->currentData().toString();
      if ( previous.isEmpty() && m_profileManager && !m_currentLoadedProfile.isEmpty() )
      {
        if ( const auto profObj = m_profileManager->profileObjectById( m_currentLoadedProfile ) )
          previous = profObj->value( QStringLiteral( "cpu" ) ).toObject().value( QStringLiteral( "governor" ) ).toString();
      }
      const QSignalBlocker blocker( m_governorCombo );
      m_governorCombo->clear();
      for ( const QJsonValue &v : doc.array() )
      {
        const QString gov = v.toString();
        if ( !gov.isEmpty() )
          m_governorCombo->addItem( gov, gov );
      }
      if ( !previous.isEmpty() )
      {
        const int idx = m_governorCombo->findData( previous );
        if ( idx >= 0 )
          m_governorCombo->setCurrentIndex( idx );
      }
    } );
}

void MainWindow::populateEppCombo()
{
  if ( !m_eppCombo || !m_UccdClient || !m_UccdClient->isConnected() )
    return;

  const quint64 gen = ++m_eppReadGen;
  readUccdAsync( this, QStringLiteral( "GetAvailableEPPs" ), {},
    [this, gen]( std::optional< QVariant > val ) {
      if ( m_closing || gen != m_eppReadGen || !m_eppCombo || !val )
        return;
      const QJsonDocument doc = QJsonDocument::fromJson( val->toString().toUtf8() );
      if ( !doc.isArray() )
        return;
      QString previous = m_eppCombo->currentData().toString();
      if ( previous.isEmpty() && m_profileManager && !m_currentLoadedProfile.isEmpty() )
      {
        if ( const auto profObj = m_profileManager->profileObjectById( m_currentLoadedProfile ) )
          previous = profObj->value( QStringLiteral( "cpu" ) ).toObject().value( QStringLiteral( "energyPerformancePreference" ) ).toString();
      }
      const QSignalBlocker blocker( m_eppCombo );
      m_eppCombo->clear();
      for ( const QJsonValue &v : doc.array() )
      {
        const QString epp = v.toString();
        if ( !epp.isEmpty() )
          m_eppCombo->addItem( epp, epp );
      }
      if ( !previous.isEmpty() )
      {
        const int idx = m_eppCombo->findData( previous );
        if ( idx >= 0 )
          m_eppCombo->setCurrentIndex( idx );
      }
    } );
}

std::optional< double > MainWindow::parseMonitorValue( const QString &str )
{
  QStringView s = QStringView( str ).trimmed();
  if ( s.isEmpty() || s == u"--" )
    return std::nullopt;

  static constexpr QStringView suffixes[] = { u"°C", u" %", u" MHz", u" W", u" RPM" };
  for ( const QStringView suffix : suffixes )
  {
    if ( s.endsWith( suffix ) )
    {
      s.chop( suffix.size() );
      break;
    }
  }

  bool ok = false;
  const double v = s.toDouble( &ok );
  return ok ? std::optional< double >( v ) : std::nullopt;
}

void MainWindow::updateFanCrosshairs()
{
  if ( !m_fanControlTab || !m_tabs || m_tabs->currentWidget() != m_fanControlTab )
    return;

  const auto cpuTemp = parseMonitorValue( m_systemMonitor->cpuTemp() );

  // CPU fan editor
  if ( auto *editor = m_fanControlTab->cpuEditor() )
  {
    const auto duty = parseMonitorValue( m_systemMonitor->cpuFanSpeed() );
    if ( cpuTemp && duty )
      editor->setCrosshair( *cpuTemp, *duty );
    else
      editor->clearCrosshair();
  }

  // GPU fan editor
  if ( auto *editor = m_fanControlTab->gpuEditor() )
  {
    auto temp = parseMonitorValue( m_systemMonitor->gpuTemp() );
    if ( !temp )
      temp = parseMonitorValue( m_systemMonitor->gpuFanTemp() );
    const auto duty = parseMonitorValue( m_systemMonitor->gpuFanSpeed() );
    if ( temp && duty )
      editor->setCrosshair( *temp, *duty );
    else
      editor->clearCrosshair();
  }

  // Water cooler fan editor (uses CPU temp as temperature source)
  if ( auto *editor = m_fanControlTab->wcFanEditor() )
  {
    const auto duty = parseMonitorValue( m_systemMonitor->waterCoolerFanSpeed() );
    if ( cpuTemp && duty )
      editor->setCrosshair( *cpuTemp, *duty );
    else
      editor->clearCrosshair();
  }

  // Pump curve editor (uses CPU temp and pump voltage level)
  if ( auto *editor = m_fanControlTab->pumpEditor() )
  {
    int pumpLevel = -1;
    const QString &lvlStr = m_systemMonitor->waterCoolerPumpLevel();
    if ( lvlStr == QLatin1String( "Off" ) )       pumpLevel = 0;
    else if ( lvlStr == QLatin1String( "Low" ) )  pumpLevel = 1;
    else if ( lvlStr == QLatin1String( "Med" ) )  pumpLevel = 2;
    else if ( lvlStr == QLatin1String( "High" ) || lvlStr == QLatin1String( "Max" ) ) pumpLevel = 3;

    if ( cpuTemp && pumpLevel >= 0 )
      editor->setCrosshair( *cpuTemp, pumpLevel );
    else
      editor->clearCrosshair();
  }
}

void MainWindow::onTabChanged( int index )
{
  const int fanTabIndex = m_fanControlTab ? m_tabs->indexOf( m_fanControlTab ) : -1;
  updateMonitoringActivity();

  // Update or clear fan curve crosshairs
  if ( index == fanTabIndex )
    updateFanCrosshairs();
  else if ( m_fanControlTab )
  {
    if ( m_fanControlTab->cpuEditor() )
      m_fanControlTab->cpuEditor()->clearCrosshair();
    if ( m_fanControlTab->gpuEditor() )
      m_fanControlTab->gpuEditor()->clearCrosshair();
    if ( m_fanControlTab->wcFanEditor() )
      m_fanControlTab->wcFanEditor()->clearCrosshair();
    if ( m_fanControlTab->pumpEditor() )
      m_fanControlTab->pumpEditor()->clearCrosshair();
  }

  // Load current keyboard backlight states when Lighting -> Keyboard tab is active
  if ( index == 4 && ( !m_lightingTabs || m_lightingTabs->currentIndex() == 0 ) )
  {
    refreshKeyboardLightingState();
  }

  // Experimental tab: refresh read-only MUX state and enforce risk-acceptance gate
  if ( m_experimentalPage && m_tabs && m_tabs->widget( index ) == m_experimentalPage )
  {
    refreshMuxState();
    refreshModeButtonAction();
    refreshLightbarPowerLimit();
    updateExperimentalLockState();
    if ( !m_experimentalRisksAccepted && !m_experimentalPromptOpen )
    {
      m_experimentalPromptOpen = true;
      QTimer::singleShot( 0, this, [this]() {
        if ( m_closing )
          return;
        m_experimentalPromptOpen = false;
        if ( m_tabs && m_tabs->currentWidget() == m_experimentalPage )
          promptExperimentalRisks();
      } );
    }
  }
  else if ( m_experimentalRiskDialog )
  {
    m_experimentalRiskDialog->reject();
  }
}

void MainWindow::updateExperimentalLockState()
{
  const bool connected = m_UccdClient && m_UccdClient->isConnected();
  if ( m_experimentalUnlockButton )
    m_experimentalUnlockButton->setVisible( !m_experimentalRisksAccepted );
  if ( m_experimentalOptionsCard )
    m_experimentalOptionsCard->setEnabled( m_experimentalRisksAccepted );
  const bool muxEditable = m_experimentalRisksAccepted && m_muxAvailable && m_muxWritable && !readOnlyPreview && !m_muxOp.busy && connected;
  if ( m_muxBootModeCombo )
    m_muxBootModeCombo->setEnabled( muxEditable );
  if ( m_muxApplyButton )
    m_muxApplyButton->setEnabled( muxEditable );
  if ( m_muxReloadButton )
    m_muxReloadButton->setEnabled( m_experimentalRisksAccepted && !m_muxOp.busy && connected );
  if ( m_modeButtonCard )
    m_modeButtonCard->setEnabled( m_experimentalRisksAccepted );
  if ( m_lightbarPowerLimitCard )
    m_lightbarPowerLimitCard->setEnabled( m_experimentalRisksAccepted );
  if ( m_lightbarPowerLimitSlider )
    m_lightbarPowerLimitSlider->setEnabled(
      m_experimentalRisksAccepted && !readOnlyPreview && !m_lightbarPowerLimitOp.busy && connected );
  const bool hotkeysEnabled = m_experimentalRisksAccepted && !readOnlyPreview && !m_modeButtonOp.busy && connected;
  for ( auto *combo : std::as_const( m_hotkeyActionCombos ) )
  {
    if ( combo )
      combo->setEnabled( hotkeysEnabled );
  }
}

void MainWindow::promptExperimentalRisks()
{
  if ( m_experimentalRisksAccepted || m_experimentalPromptOpen )
    return;
  m_experimentalPromptOpen = true;

  auto *dlg = new QDialog( this );
  m_experimentalRiskDialog = dlg;
  dlg->setAttribute( Qt::WA_DeleteOnClose );
  dlg->setWindowTitle( "Experimental Features Warning" );
  dlg->setModal( true );
  dlg->setMinimumWidth( 440 );

  auto *layout = new QVBoxLayout( dlg );
  layout->setContentsMargins( 20, 18, 20, 18 );
  layout->setSpacing( 14 );

  auto *heading = new QLabel( "Experimental & Unstable Features", dlg );
  heading->setObjectName( "cardTitle" );
  layout->addWidget( heading );

  auto *body = new QLabel(
      "The settings in the Experimental tab are experimental and unstable. "
      "Changing firmware-level options such as the Display MUX Switch may cause display issues, "
      "unexpected behavior, or require resetting BIOS settings.\n\n"
      "No Experimental setting will work until you explicitly accept these risks.",
      dlg );
  body->setWordWrap( true );
  layout->addWidget( body );

  auto *dontShowAgain = new QCheckBox( "Don't show again", dlg );
  dontShowAgain->setObjectName( "experimentalDontShowAgain" );
  layout->addWidget( dontShowAgain );

  auto *buttons = new QHBoxLayout();
  buttons->addStretch( 1 );
  auto *cancelBtn = new QPushButton( "Cancel", dlg );
  auto *acceptBtn = new QPushButton( "I accept the risks", dlg );
  acceptBtn->setObjectName( "experimentalAcceptRisks" );
  acceptBtn->setProperty( "primary", true );
  buttons->addWidget( cancelBtn );
  buttons->addWidget( acceptBtn );
  layout->addLayout( buttons );

  connect( cancelBtn, &QPushButton::clicked, dlg, &QDialog::reject );
  connect( acceptBtn, &QPushButton::clicked, dlg, &QDialog::accept );
  connect( dlg, &QDialog::finished, this, [this, dontShowAgain]( int result ) {
    if ( m_closing )
      return;
    m_experimentalPromptOpen = false;
    if ( result == QDialog::Accepted )
    {
      m_experimentalRisksAccepted = true;
      if ( dontShowAgain->isChecked() && !readOnlyPreview )
      {
        QSettings( "UniwillControlCenter", "desktop" )
            .setValue( "experimentalRisksAcceptedPermanently", true );
      }
    }
    updateExperimentalLockState();
  } );

  dlg->open();
}

void MainWindow::applyMuxStateJson( const QJsonObject &obj )
{
  if ( !m_muxActiveGpuLabel || !m_muxBootModeCombo || !m_muxStatusLabel )
    return;
  m_muxAvailable = obj[QStringLiteral( "available" )].toBool( false );
  if ( !m_muxAvailable )
  {
    m_muxSupportsDds = true;
    m_muxWritable = true;
    m_lastMuxBootMode.clear();
    m_muxActiveGpuLabel->setText( QStringLiteral( "Unavailable" ) );
    m_muxStatusLabel->setText( QStringLiteral( "Hardware Display MUX (uwcc ACPI MXDM/MXDS) is not supported or daemon is disconnected." ) );
    updateExperimentalLockState();
    return;
  }

  const QString activeGpu = obj[QStringLiteral( "activeGpu" )].toString( QStringLiteral( "unknown" ) );
  const QString bootMode = obj[QStringLiteral( "bootMode" )].toString( QStringLiteral( "unknown" ) ).trimmed().toLower();
  const QString controlMode = obj[QStringLiteral( "controlMode" )].toString();
  const bool firmwareManaged = obj[QStringLiteral( "firmwareManaged" )].toBool( false )
      || controlMode.compare( QLatin1String( "FirmwareManaged" ), Qt::CaseInsensitive ) == 0
      || controlMode.compare( QLatin1String( "firmware_managed" ), Qt::CaseInsensitive ) == 0
      || bootMode.compare( QLatin1String( "FirmwareManaged" ), Qt::CaseInsensitive ) == 0
      || bootMode.compare( QLatin1String( "firmware_managed" ), Qt::CaseInsensitive ) == 0;
  m_muxSupportsDds = obj.contains( QStringLiteral( "supportsDds" ) )
      ? obj[QStringLiteral( "supportsDds" )].toBool( true )
      : true;
  m_muxWritable = ( obj.contains( QStringLiteral( "writable" ) )
      ? obj[QStringLiteral( "writable" )].toBool( true )
      : true ) && !firmwareManaged;

  m_muxActiveGpuLabel->setText( activeGpu == QLatin1String( "dgpu" ) ? QStringLiteral( "Discrete GPU (dGPU)" )
                               : activeGpu == QLatin1String( "igpu" ) ? QStringLiteral( "Integrated GPU (iGPU)" )
                                                                      : QStringLiteral( "Unknown" ) );

  const QSignalBlocker blocked( m_muxBootModeCombo );
  QSet< QString > advertisedModes;
  bool hasAdvertisedModes = false;
  if ( obj[QStringLiteral( "supportedModes" )].isArray() )
  {
    const QJsonArray modesArr = obj[QStringLiteral( "supportedModes" )].toArray();
    for ( const QJsonValue &v : modesArr )
    {
      const QString m = v.toString().trimmed().toLower();
      if ( !m.isEmpty() )
      {
        advertisedModes.insert( m );
        hasAdvertisedModes = true;
      }
    }
  }
  const struct { const char *key; const char *label; } kAllMuxModes[] = {
    { "dynamic",   "Dynamic (Advanced Optimus)" },
    { "dgpu_only", "dGPU Only (Discrete)" },
    { "igpu_only", "iGPU Only (Integrated)" },
    { "mshybrid",  "MSHybrid (Optimus)" },
  };
  m_muxBootModeCombo->clear();
  for ( const auto &entry : kAllMuxModes )
  {
    const QString key = QString::fromLatin1( entry.key );
    if ( key == QLatin1String( "dynamic" ) && !m_muxSupportsDds )
      continue;
    if ( hasAdvertisedModes && !advertisedModes.contains( key ) )
      continue;
    m_muxBootModeCombo->addItem( QString::fromLatin1( entry.label ), key );
  }

  const int idx = m_muxBootModeCombo->findData( bootMode );
  const QString pendingBootMode = obj[QStringLiteral( "pendingBootMode" )].toString().trimmed().toLower();
  const bool hasPending = !pendingBootMode.isEmpty() && pendingBootMode != bootMode;
  const bool coldRebootRequired = obj[QStringLiteral( "coldRebootRequired" )].toBool( false );
  const int pendingIdx = !pendingBootMode.isEmpty() ? m_muxBootModeCombo->findData( pendingBootMode ) : -1;
  if ( pendingIdx >= 0 && pendingBootMode != bootMode )
  {
    m_muxBootModeCombo->setCurrentIndex( pendingIdx );
    m_lastMuxBootMode = pendingBootMode;
  }
  else if ( idx >= 0 )
  {
    m_muxBootModeCombo->setCurrentIndex( idx );
    m_lastMuxBootMode = bootMode;
  }
  else
  {
    m_lastMuxBootMode.clear();
  }
  const QString modeText = idx >= 0 ? m_muxBootModeCombo->itemText( idx ) : bootMode;
  const QString pendingText = pendingIdx >= 0 ? m_muxBootModeCombo->itemText( pendingIdx ) : pendingBootMode;
  if ( hasPending && !pendingText.isEmpty() )
  {
    if ( !m_muxWritable )
    {
      m_muxStatusLabel->setText( QStringLiteral( "Current BIOS boot mode: %1 — pending: %2 (read-only: firmware-managed)" )
                                     .arg( modeText, pendingText ) );
    }
    else if ( coldRebootRequired )
    {
      m_muxStatusLabel->setText( QStringLiteral( "Current BIOS boot mode: %1 — pending: %2 (full power-off / cold reboot required)" )
                                     .arg( modeText, pendingText ) );
    }
    else
    {
      m_muxStatusLabel->setText( QStringLiteral( "Current BIOS boot mode: %1 — pending: %2 (reboot required)" )
                                     .arg( modeText, pendingText ) );
    }
  }
  else
  {
    m_muxStatusLabel->setText( m_muxWritable
        ? QStringLiteral( "Current BIOS boot mode: %1" ).arg( modeText )
        : QStringLiteral( "Current BIOS boot mode: %1 (read-only: firmware-managed)" ).arg( modeText ) );
  }
  updateExperimentalLockState();
}

void MainWindow::refreshMuxState()
{
  if ( !m_UccdClient || !m_muxActiveGpuLabel || !m_muxBootModeCombo || !m_muxStatusLabel || m_muxOp.busy )
    return;
  const quint64 gen = m_muxOp.beginRead();
  if ( !m_UccdClient->isConnected() )
  {
    m_muxAvailable = false;
    m_muxSupportsDds = true;
    m_muxWritable = true;
    m_muxActiveGpuLabel->setText( QStringLiteral( "Unavailable" ) );
    m_muxStatusLabel->setText( QStringLiteral( "Daemon is disconnected." ) );
    updateExperimentalLockState();
    return;
  }
  readUccdAsync( this, QStringLiteral( "GetMuxStateJSON" ), {},
    [this, gen]( std::optional< QVariant > val ) {
      if ( m_closing || !m_muxOp.isCurrentRead( gen ) || m_muxOp.busy || !m_muxActiveGpuLabel || !m_muxBootModeCombo || !m_muxStatusLabel )
        return;
      const auto doc = val ? QJsonDocument::fromJson( val->toString().toUtf8() ) : QJsonDocument();
      const QJsonObject obj = doc.isObject() ? doc.object() : QJsonObject();
      applyMuxStateJson( obj );
    } );
}

void MainWindow::applyMuxBootMode()
{
  if ( !m_experimentalRisksAccepted || readOnlyPreview || !m_muxAvailable || !m_muxWritable || m_muxOp.busy
       || !m_UccdClient || !m_UccdClient->isConnected() || !m_muxBootModeCombo )
    return;
  const QString mode = m_muxBootModeCombo->currentData().toString();
  if ( mode.isEmpty() )
    return;
  const QString previousMode = m_lastMuxBootMode;
  const QString labelText = m_muxBootModeCombo->currentText();
  const quint64 gen = m_muxOp.begin();
  updateExperimentalLockState();
  if ( m_muxStatusLabel )
    m_muxStatusLabel->setText( QStringLiteral( "Saving Display MUX boot mode..." ) );
  m_UccdClient->setMuxBootModeAsync( mode.toStdString(), this,
    [this, gen, mode, previousMode, labelText]( bool ok, const QString &error ) {
      if ( m_closing || !m_muxOp.isCurrent( gen ) )
        return;
      m_muxOp.finish( gen );
      if ( ok )
      {
        m_lastMuxBootMode = mode;
        statusBar()->showMessage( QStringLiteral( "Display MUX boot mode updated — reboot required to apply" ), 5000 );
        if ( m_muxStatusLabel )
          m_muxStatusLabel->setText( QStringLiteral( "Saved BIOS boot mode: %1 (reboot required)" ).arg( labelText ) );
        refreshMuxState();
      }
      else
      {
        if ( m_muxBootModeCombo && !previousMode.isEmpty() )
        {
          const QSignalBlocker blocked( m_muxBootModeCombo );
          const int prevIdx = m_muxBootModeCombo->findData( previousMode );
          if ( prevIdx >= 0 )
            m_muxBootModeCombo->setCurrentIndex( prevIdx );
        }
        const QString msg = error.isEmpty()
          ? QStringLiteral( "Failed to write Display MUX boot mode via uwcc." )
          : QStringLiteral( "Failed to update Display MUX boot mode: %1" ).arg( error );
        statusBar()->showMessage( msg, 5000 );
        if ( m_muxStatusLabel )
          m_muxStatusLabel->setText( msg );
      }
      updateExperimentalLockState();
    } );
}

void MainWindow::refreshModeButtonAction()
{
  if ( !m_UccdClient || m_hotkeyActionCombos.isEmpty() || !m_modeButtonStatusLabel || m_modeButtonOp.busy )
    return;
  const quint64 gen = m_modeButtonOp.beginRead();
  if ( !m_UccdClient->isConnected() )
  {
    m_syncedHotkeyKeys.clear();
    m_modeButtonStatusLabel->setText( QStringLiteral( "Daemon is disconnected." ) );
    updateExperimentalLockState();
    return;
  }
  m_UccdClient->getHotkeyActionsJsonAsync( this,
    [this, gen]( const std::optional< std::string > &rawJson, const QString &error ) {
      if ( m_closing || !m_modeButtonOp.isCurrentRead( gen ) || m_modeButtonOp.busy || !m_modeButtonStatusLabel )
        return;
      if ( !rawJson )
      {
        m_syncedHotkeyKeys.clear();
        m_modeButtonStatusLabel->setText(
          error.isEmpty()
            ? QStringLiteral( "Hardware hotkey actions unavailable from daemon." )
            : QStringLiteral( "Failed to read hotkey actions: %1" ).arg( error ) );
        updateExperimentalLockState();
        return;
      }
      const QJsonDocument doc = QJsonDocument::fromJson(
        QByteArray::fromRawData( rawJson->data(), static_cast< qsizetype >( rawJson->size() ) ) );
      if ( !doc.isObject() )
      {
        m_syncedHotkeyKeys.clear();
        m_modeButtonStatusLabel->setText( QStringLiteral( "Invalid hotkey actions JSON from daemon." ) );
        updateExperimentalLockState();
        return;
      }
      const QJsonObject obj = doc.object();
      m_syncedHotkeyKeys.clear();
      for ( auto it = m_hotkeyActionCombos.constBegin(); it != m_hotkeyActionCombos.constEnd(); ++it )
      {
        const QString &key = it.key();
        QComboBox *combo = it.value();
        if ( !combo )
          continue;
        QString actStr = obj.value( key ).toString().trimmed();
        if ( key == QLatin1String( "mode_button" ) && actStr == QLatin1String( "default" ) )
          actStr = QStringLiteral( "firmware" );
        if ( actStr.isEmpty() )
          continue;
        const int idx = combo->findData( actStr );
        if ( idx >= 0 )
        {
          m_lastHotkeyActions.insert( key, actStr );
          const QSignalBlocker blocked( combo );
          combo->setCurrentIndex( idx );
          m_syncedHotkeyKeys.insert( key );
        }
      }
      const bool anyMatched = !m_syncedHotkeyKeys.isEmpty();
      m_modeButtonStatusLabel->setText(
        anyMatched
          ? QStringLiteral( "Hardware hotkey mappings synced with daemon." )
          : QStringLiteral( "No recognized hotkey mappings returned by daemon." ) );
      updateExperimentalLockState();
    } );
}

void MainWindow::applyHotkeyAction( const QString &key )
{
  QComboBox *combo = m_hotkeyActionCombos.value( key, nullptr );
  if ( !m_experimentalRisksAccepted || readOnlyPreview || !m_UccdClient || !combo || m_modeButtonOp.busy )
    return;
  const QString newAction = combo->currentData().toString();
  const QString previousAction = m_lastHotkeyActions.value( key, defaultHotkeyAction( key ) );
  if ( newAction.isEmpty() || ( m_syncedHotkeyKeys.contains( key ) && newAction == previousAction ) )
    return;
  const quint64 gen = m_modeButtonOp.begin();
  const QString labelText = combo->currentText();
  updateExperimentalLockState();
  if ( m_modeButtonStatusLabel )
    m_modeButtonStatusLabel->setText( QStringLiteral( "Applying %1 → %2…" ).arg( key, labelText ) );

  m_UccdClient->setHotkeyActionAsync( key.toStdString(), newAction.toStdString(), this,
    [this, gen, key, newAction, previousAction, labelText]( bool ok, const QString &error ) {
      if ( m_closing || !m_modeButtonOp.isCurrent( gen ) )
        return;
      m_modeButtonOp.finish( gen );
      if ( ok )
      {
        m_lastHotkeyActions.insert( key, newAction );
        m_syncedHotkeyKeys.insert( key );
        const QString msg = QStringLiteral( "Hotkey '%1' updated: %2" ).arg( key, labelText );
        if ( m_modeButtonStatusLabel )
          m_modeButtonStatusLabel->setText( msg );
        statusBar()->showMessage( msg, 4000 );
      }
      else
      {
        if ( QComboBox *target = m_hotkeyActionCombos.value( key, nullptr ) )
        {
          const QSignalBlocker blocked( target );
          const int prevIdx = target->findData( previousAction );
          if ( prevIdx >= 0 )
            target->setCurrentIndex( prevIdx );
        }
        const QString msg = error.isEmpty()
          ? QStringLiteral( "Failed to update hotkey '%1' (Polkit/D-Bus rejected)." ).arg( key )
          : QStringLiteral( "Failed to update hotkey '%1': %2" ).arg( key, error );
        if ( m_modeButtonStatusLabel )
          m_modeButtonStatusLabel->setText( msg );
        statusBar()->showMessage( msg, 5000 );
      }
      updateExperimentalLockState();
    } );
}

void MainWindow::refreshLightbarPowerLimit()
{
  if ( !m_UccdClient || !m_UccdClient->isConnected() )
  {
    if ( m_lightbarPowerLimitStatusLabel )
      m_lightbarPowerLimitStatusLabel->setText( QStringLiteral( "UCC daemon unavailable." ) );
    return;
  }
  if ( m_lightbarPowerLimitOp.busy )
    return;
  const quint64 gen = m_lightbarPowerLimitOp.beginRead();
  m_UccdClient->getLightbarPowerLimitPercentAsync( this,
    [this, gen]( const std::optional< int > &val, const QString &error ) {
      if ( m_closing || !m_lightbarPowerLimitOp.isCurrentRead( gen ) || m_lightbarPowerLimitOp.busy )
        return;
      if ( val.has_value() && *val >= 10 && *val <= 100 )
      {
        const int clamped = *val;
        m_lastLightbarPowerLimit = clamped;
        if ( m_lightbarPowerLimitSlider && !m_lightbarPowerLimitSlider->isSliderDown() )
        {
          const QSignalBlocker blocked( m_lightbarPowerLimitSlider );
          m_lightbarPowerLimitSlider->setValue( clamped );
        }
        if ( m_lightbarPowerLimitValueLabel )
          m_lightbarPowerLimitValueLabel->setText( QStringLiteral( "%1%" ).arg( clamped ) );
        if ( m_lightbarPowerLimitStatusLabel )
          m_lightbarPowerLimitStatusLabel->setText(
            clamped >= 100
              ? QStringLiteral( "Power limit disabled (100% uncapped)." )
              : QStringLiteral( "Active RGB power budget: %1%." ).arg( clamped ) );
      }
      else if ( m_lightbarPowerLimitStatusLabel )
      {
        m_lightbarPowerLimitStatusLabel->setText(
          error.isEmpty() ? QStringLiteral( "Failed to read lightbar power limit." ) : error );
      }
      updateExperimentalLockState();
    } );
}

void MainWindow::applyLightbarPowerLimit( int percent )
{
  if ( !m_experimentalRisksAccepted || readOnlyPreview || !m_UccdClient || m_lightbarPowerLimitOp.busy )
    return;
  const int clamped = qBound( 10, percent, 100 );
  if ( clamped == m_lastLightbarPowerLimit )
    return;
  const int previous = m_lastLightbarPowerLimit;
  const quint64 gen = m_lightbarPowerLimitOp.begin();
  updateExperimentalLockState();
  if ( m_lightbarPowerLimitStatusLabel )
    m_lightbarPowerLimitStatusLabel->setText( QStringLiteral( "Applying %1%…" ).arg( clamped ) );
  m_UccdClient->setLightbarPowerLimitPercentAsync( clamped, this,
    [this, gen, clamped, previous]( bool ok, const QString &error ) {
      if ( m_closing || !m_lightbarPowerLimitOp.isCurrent( gen ) )
        return;
      m_lightbarPowerLimitOp.finish( gen );
      if ( ok )
      {
        m_lastLightbarPowerLimit = clamped;
        const QString msg = clamped >= 100
          ? QStringLiteral( "Lightbar power limit disabled (100% uncapped)." )
          : QStringLiteral( "Lightbar power budget updated: %1%." ).arg( clamped );
        if ( m_lightbarPowerLimitStatusLabel )
          m_lightbarPowerLimitStatusLabel->setText( msg );
        statusBar()->showMessage( msg, 4000 );
      }
      else
      {
        if ( m_lightbarPowerLimitSlider )
        {
          const QSignalBlocker blocked( m_lightbarPowerLimitSlider );
          m_lightbarPowerLimitSlider->setValue( previous );
        }
        if ( m_lightbarPowerLimitValueLabel )
          m_lightbarPowerLimitValueLabel->setText( QStringLiteral( "%1%" ).arg( previous ) );
        const QString msg = error.isEmpty()
          ? QStringLiteral( "Failed to update lightbar power limit." )
          : QStringLiteral( "Failed to update lightbar power limit: %1" ).arg( error );
        if ( m_lightbarPowerLimitStatusLabel )
          m_lightbarPowerLimitStatusLabel->setText( msg );
        statusBar()->showMessage( msg, 5000 );
      }
      updateExperimentalLockState();
    } );
}

void MainWindow::refreshKeyboardLightingState( bool force )
{
  const quint64 gen = ++m_keyboardLightingGen;
  if ( ( force || ( !m_keyboardProfileDirty && !m_keyboardMutationOp.busy ) )
       && ( m_keyboardVisualizer || m_keyboardBrightnessSlider ) )
  {
    readUccdAsync( this, QStringLiteral( "GetKeyboardBacklightStatesJSON" ), {},
      [this, gen, force]( std::optional< QVariant > val ) {
        if ( m_closing || gen != m_keyboardLightingGen || !m_UccdClient || !m_UccdClient->isConnected() )
          return;
        if ( !force && ( m_keyboardProfileDirty || m_keyboardMutationOp.busy ) )
          return;
        if ( !val || ( !m_keyboardVisualizer && !m_keyboardBrightnessSlider ) )
          return;
        const QJsonDocument statesDoc = QJsonDocument::fromJson( val->toString().toUtf8() );
        if ( !statesDoc.isArray() )
          return;
        const QJsonArray statesArray = statesDoc.array();
        if ( m_keyboardVisualizer )
        {
          const QSignalBlocker visBlocker( m_keyboardVisualizer );
          m_keyboardVisualizer->updateFromJSON( statesArray );
        }

        // Read brightness (and single-zone color when visualizer is absent) from live hardware states
        if ( !statesArray.isEmpty() )
        {
          const QJsonObject first = statesArray[0].toObject();
          bool labelsNeedUpdate = false;
          if ( !m_keyboardVisualizer
               && first.contains( "red" ) && first.contains( "green" ) && first.contains( "blue" ) )
          {
            m_singleZoneKeyboardColor = QColor(
              qBound( 0, first["red"].toInt(), 255 ),
              qBound( 0, first["green"].toInt(), 255 ),
              qBound( 0, first["blue"].toInt(), 255 ) );
            labelsNeedUpdate = true;
          }
          const int hwBrightness = first["brightness"].toInt( -1 );
          if ( hwBrightness >= 0 && m_keyboardBrightnessSlider && !m_keyboardBrightnessSlider->isSliderDown() )
          {
            const QSignalBlocker sliderBlocker( m_keyboardBrightnessSlider );
            m_keyboardBrightnessSlider->setValue( hwBrightness );
            labelsNeedUpdate = true;
          }
          if ( labelsNeedUpdate || m_keyboardVisualizer )
            updateKeyboardAppearanceLabels( true );
        }
      } );
  }

  // Reload keyboard profiles and reflect the active profile selection without pushing stale
  // profile brightness/colors over live hardware state.
  reloadKeyboardProfiles();
  if ( !m_keyboardProfileDirty && !m_keyboardMutationOp.busy )
  {
    const QString liveKbId = m_profileManager->activeKeyboardProfileId();
    if ( !selectComboByData( m_keyboardProfileCombo, liveKbId ) )
    {
      if ( QString activeProfileId = m_profileManager->activeProfileId(); !activeProfileId.isEmpty() )
      {
        if ( const auto obj = m_profileManager->profileObjectById( activeProfileId ) )
        {
          const QString keyboardProfileId = obj->value( QStringLiteral( "selectedKeyboardProfile" ) ).toString();
          selectComboByData( m_keyboardProfileCombo, keyboardProfileId );
        }
      }
    }
  }
}

// Profile page slots
void MainWindow::onCustomKeyboardProfilesChanged()
{
  // Remember current selection so we can restore it after rebuild
  QString prevId = m_profileKeyboardProfileCombo->currentData().toString();

  // Repopulate keyboard profile combos with ID userData
  m_profileKeyboardProfileCombo->blockSignals( true );
  m_profileKeyboardProfileCombo->clear();
  for ( const auto &v : m_profileManager->customKeyboardProfilesData() )
  {
    if ( v.isObject() )
    {
      QJsonObject o = v.toObject();
      m_profileKeyboardProfileCombo->addItem( o["name"].toString(), o["id"].toString() );
    }
  }

  // Restore previous selection by ID
  if ( !prevId.isEmpty() )
  {
    const int idx = m_profileKeyboardProfileCombo->findData( prevId );
    if ( idx >= 0 )
      m_profileKeyboardProfileCombo->setCurrentIndex( idx );
  }
  m_profileKeyboardProfileCombo->blockSignals( false );

  reloadKeyboardProfiles();
}

void MainWindow::onProfileIndexChanged( int index )
{
  if ( index >= 0 )
  {
    QString profileName = m_profileCombo->currentText();
    QString profileId = m_profileCombo->currentData().toString();
    qDebug() << "Profile selected:" << profileName << "at index" << index;
    m_selectedProfileIndex = index;
    loadProfileDetails( profileId );
    updateButtonStates();
    statusBar()->showMessage( "Profile selected: " + profileName + " (click Apply to activate)" );
    if(m_entrance && m_tabs->currentIndex()==1) m_entrance->play();
  }
}

void MainWindow::onAllProfilesChanged()
{
  const QString prevId = m_profileCombo ? m_profileCombo->currentData().toString() : QString();
  const bool keepUnsavedEdits = ( m_saveOp.busy || m_profileChanged ) && !prevId.isEmpty();
  const QString prevEditText = ( keepUnsavedEdits && m_profileCombo && m_profileCombo->lineEdit() )
    ? m_profileCombo->lineEdit()->text()
    : QString();

  // Block combo signals to prevent cascading loadProfileDetails calls
  // while we repopulate the list.
  m_profileCombo->blockSignals( true );
  m_profileCombo->clear();
  // Populate combo with name + ID userData
  const QJsonArray &defaultData = m_profileManager->defaultProfilesData();
  const QJsonArray &customData = m_profileManager->customProfilesData();
  for ( const auto &p : defaultData )
  {
    if ( p.isObject() )
      m_profileCombo->addItem( p.toObject()["name"].toString(), p.toObject()["id"].toString() );
  }
  for ( const auto &p : customData )
  {
    if ( p.isObject() )
      m_profileCombo->addItem( p.toObject()["name"].toString(), p.toObject()["id"].toString() );
  }

  int targetIdx = !prevId.isEmpty() ? m_profileCombo->findData( prevId ) : -1;
  if ( targetIdx < 0 )
    targetIdx = m_profileCombo->findData( m_profileManager->activeProfileId() );
  if ( targetIdx < 0 && m_profileCombo->count() > 0 )
    targetIdx = 0;
  m_profileCombo->setCurrentIndex( targetIdx );
  if ( keepUnsavedEdits && targetIdx >= 0
       && m_profileCombo->itemData( targetIdx ).toString() == prevId
       && !prevEditText.isEmpty() && m_profileCombo->isEditable() )
  {
    m_profileCombo->setEditText( prevEditText );
  }
  m_profileCombo->blockSignals( false );
  m_selectedProfileIndex = targetIdx;

  const QString targetId = ( targetIdx >= 0 )
    ? m_profileCombo->itemData( targetIdx ).toString()
    : m_profileManager->activeProfileId();
  const bool prevStillExists = !prevId.isEmpty() && targetId == prevId;

  // Custom profiles may have changed; rebuild fan profile combos before loading profile details
  // without triggering a redundant onFanProfileChanged() call when loadProfileDetails() will load it.
  const bool willLoadProfile = !( keepUnsavedEdits && prevStillExists ) && !targetId.isEmpty();
  reloadFanProfiles( !willLoadProfile );

  // Load selected/active profile details unless preserving in-progress edits on the same profile
  if ( willLoadProfile )
    loadProfileDetails( targetId );

  // Override stored keyboard/fan profile with the daemon's live state.
  // A remote client (e.g. tray applet) may have changed the sub-profile
  // while the GUI was not running or the ProfileChanged signal may have
  // arrived with updated sub-profile IDs.
  if ( !( keepUnsavedEdits && prevStillExists ) && targetId == m_profileManager->activeProfileId() )
  {
    const QString liveKbId = m_profileManager->activeKeyboardProfileId();
    const QString liveFpId = m_profileManager->activeFanProfileId();
    const QString currentKbId = m_keyboardProfileCombo ? m_keyboardProfileCombo->currentData().toString() : QString();
    const QString profileKbId = m_profileKeyboardProfileCombo ? m_profileKeyboardProfileCombo->currentData().toString() : QString();
    if ( !liveKbId.isEmpty() && ( liveKbId != currentKbId || liveKbId != profileKbId ) )
      updateKeyboardEditorFromProfile( liveKbId );
    const QString profileFpId = m_profileFanProfileCombo ? m_profileFanProfileCombo->currentData().toString() : QString();
    if ( !liveFpId.isEmpty() && ( liveFpId != m_currentFanProfile || liveFpId != profileFpId ) )
      updateFanEditorFromProfile( liveFpId );
  }

  // Ensure buttons reflect current profile set (remove/save button availability etc.)
  updateButtonStates();
}

void MainWindow::updateSidebarConnectionStatus( bool connected )
{
  if ( !m_sidebarConnectionLabel || !m_sidebarConnectionIndicator )
    return;

  if ( connected )
  {
    m_resumingFromSleep = false;
    if ( m_resumeGraceTimer )
      m_resumeGraceTimer->stop();
    m_sidebarConnectionLabel->setText( QStringLiteral( "Service connected" ) );
    m_sidebarConnectionIndicator->setText( QStringLiteral( "●" ) );
    m_sidebarConnectionIndicator->setProperty( "status", QStringLiteral( "success" ) );
  }
  else if ( m_resumingFromSleep )
  {
    m_sidebarConnectionLabel->setText( QStringLiteral( "Resuming from sleep…" ) );
    m_sidebarConnectionIndicator->setText( QStringLiteral( "○" ) );
    m_sidebarConnectionIndicator->setProperty( "status", QStringLiteral( "warning" ) );
  }
  else
  {
    m_sidebarConnectionLabel->setText( QStringLiteral( "Service unavailable" ) );
    m_sidebarConnectionIndicator->setText( QStringLiteral( "○" ) );
    m_sidebarConnectionIndicator->setProperty( "status", QStringLiteral( "muted" ) );
  }

  m_sidebarConnectionIndicator->style()->unpolish( m_sidebarConnectionIndicator );
  m_sidebarConnectionIndicator->style()->polish( m_sidebarConnectionIndicator );
}

void MainWindow::updateConnectionStatusLabel()
{
  if ( !m_connectionLabel )
    return;

  // Only update if currently connected
  if ( !m_UccdClient->isConnected() )
    return;

  QString profileName = m_profileManager->activeProfileName();
  if ( profileName.isEmpty() )
    profileName = QStringLiteral( "Unknown" );

  m_connectionLabel->setText(
    QString("Profile: %1").arg(profileName) );
}

void MainWindow::onPrepareForSleep( bool goingToSleep )
{
  if ( goingToSleep || m_closing )
    return;
  m_resumingFromSleep = true;
  if ( m_resumeGraceTimer )
    m_resumeGraceTimer->start();
  const bool connected = m_UccdClient && m_UccdClient->isConnected();
  if ( !connected )
  {
    updateSidebarConnectionStatus( false );
    if ( m_connectionLabel )
      m_connectionLabel->setText( QStringLiteral( "Resuming from sleep…" ) );
  }
  else
  {
    updateConnectionStatusLabel();
  }
  if ( connected && m_profileManager )
    m_profileManager->refreshAsync();
  // Set status bar message after refreshAsync() so profile-load signals cannot overwrite it (#47).
  statusBar()->showMessage( QStringLiteral( "Resuming from sleep…" ), 5000 );
}

void MainWindow::onActiveProfileIndexChanged()
{
  if ( m_profileChanged || m_saveOp.busy )
  {
    updateButtonStates();
    return;
  }
  int activeIndex = m_profileManager->activeProfileIndex();
  if ( m_profileCombo->currentIndex() != activeIndex )
  {
    m_profileCombo->blockSignals( true );
    m_profileCombo->setCurrentIndex( activeIndex );
    m_profileCombo->blockSignals( false );
  }
  m_selectedProfileIndex = activeIndex;
  const QString activeId = activeIndex >= 0 ? m_profileCombo->itemData( activeIndex ).toString() : QString();
  if ( !activeId.isEmpty() && activeId != m_currentLoadedProfile )
    loadProfileDetails( activeId );
  updateButtonStates();
}

// Profile detail control slot implementations
void MainWindow::onBrightnessSliderChanged( int value )
{
  m_brightnessValueLabel->setText( QString::number( value ) + "%" );
}

void MainWindow::onCpuCoresChanged( int value )
{
  if(m_cpuCoreSelection) m_cpuCoreSelection->setLegacyCount(value);
  m_cpuCoresValue->setText( QString::number( value ) );
}

// Sub-profile sync helpers: update combo + editor without writing to hardware

void MainWindow::updateKeyboardEditorFromProfile( const QString &keyboardProfileId )
{
  if ( m_keyboardProfileDirty || m_keyboardMutationOp.busy )
    return;

  selectComboByData( m_keyboardProfileCombo, keyboardProfileId );
  if ( !m_profileChanged && !m_saveOp.busy
       && m_profileManager
       && m_currentLoadedProfile == m_profileManager->activeProfileId() )
    selectComboByData( m_profileKeyboardProfileCombo, keyboardProfileId );

  // Update the keyboard visualizer without writing to hardware
  QString json = m_profileManager->getKeyboardProfile( keyboardProfileId );
  if ( json.isEmpty() || json == "{}" )
    return;

  QJsonDocument doc = QJsonDocument::fromJson( json.toUtf8() );
  int brightness = -1;
  QJsonArray statesArray;
  if ( doc.isObject() )
  {
    QJsonObject obj = doc.object();
    brightness = obj.value( "brightness" ).toInt( -1 );
    statesArray = obj.value( "states" ).toArray();
  }
  else if ( doc.isArray() )
  {
    statesArray = doc.array();
  }
  else
  {
    return;
  }

  m_keyboardProfileDirty = false;
  int effectiveBrightness = brightness;
  if ( !statesArray.isEmpty() )
  {
    bool hasPerKeyBrightness = false;
    int firstPerKeyBrightness = -1;
    for ( int i = 0; i < statesArray.size(); ++i )
    {
      if ( statesArray[i].isObject() )
      {
        QJsonObject st = statesArray[i].toObject();
        const int keyBr = st.contains( "brightness" ) ? st["brightness"].toInt( -1 ) : -1;
        if ( keyBr >= 0 )
        {
          hasPerKeyBrightness = true;
          if ( firstPerKeyBrightness < 0 )
            firstPerKeyBrightness = keyBr;
        }
        else if ( brightness >= 0 )
        {
          st["brightness"] = brightness;
          statesArray[i] = st;
        }
      }
    }
    if ( hasPerKeyBrightness && firstPerKeyBrightness >= 0 )
      effectiveBrightness = firstPerKeyBrightness;
    if ( statesArray.first().isObject() )
    {
      const QJsonObject first = statesArray.first().toObject();
      if ( first.contains( "red" ) && first.contains( "green" ) && first.contains( "blue" ) )
        m_singleZoneKeyboardColor = QColor(
          qBound( 0, first["red"].toInt(), 255 ),
          qBound( 0, first["green"].toInt(), 255 ),
          qBound( 0, first["blue"].toInt(), 255 ) );
    }
  }

  ++m_keyboardLightingGen;

  if ( !statesArray.isEmpty() && m_keyboardVisualizer )
  {
    m_keyboardVisualizer->blockSignals( true );
    m_keyboardVisualizer->updateFromJSON( statesArray );
    m_keyboardVisualizer->blockSignals( false );
  }

  if ( effectiveBrightness >= 0 && m_keyboardBrightnessSlider && !m_keyboardBrightnessSlider->isSliderDown() )
  {
    m_keyboardBrightnessSlider->blockSignals( true );
    m_keyboardBrightnessSlider->setValue( effectiveBrightness );
    m_keyboardBrightnessSlider->blockSignals( false );
  }

  updateKeyboardAppearanceLabels();
  updateKeyboardProfileButtonStates();
}

void MainWindow::updateFanEditorFromProfile( const QString &fanProfileId )
{
  if ( isFanMutationBusy() || m_fanApplyOp.busy )
    return;

  const bool selectedInTab = m_fanControlTab
      && selectComboByData( m_fanControlTab->fanProfileCombo(), fanProfileId );
  if ( !m_profileChanged && !m_saveOp.busy
       && m_profileManager
       && m_currentLoadedProfile == m_profileManager->activeProfileId() )
    selectComboByData( m_profileFanProfileCombo, fanProfileId );

  // Load fan curve data into editors only when the profile is selected in FanControlTab
  if ( selectedInTab )
    onFanProfileChanged( fanProfileId );
}

void MainWindow::onMaxFrequencyChanged( int value )
{
  m_maxFrequencyValue->setText( formatFreqGHz( value ) );
}

void MainWindow::onODMPowerLimit1Changed( int value )
{
  m_odmPowerLimit1Value->setText( QString::number( value ) + " W" );
}

void MainWindow::onODMPowerLimit2Changed( int value )
{
  m_odmPowerLimit2Value->setText( QString::number( value ) + " W" );
}

void MainWindow::onODMPowerLimit3Changed( int value )
{
  m_odmPowerLimit3Value->setText( QString::number( value ) + " W" );
}

void MainWindow::onCtgpSliderChanged( int value )
{
  m_ctgpValueLabel->setText( QString::number( value ) + " W" );
}

void MainWindow::onCpuMaxTempChanged( int value )
{
  if ( !m_cpuMaxTempValue )
    return;
  if ( m_cpuMaxTempCheckBox && !m_cpuMaxTempCheckBox->isChecked() )
    m_cpuMaxTempValue->setText( QStringLiteral( "Default" ) );
  else
    m_cpuMaxTempValue->setText( QString::number( value ) + QStringLiteral( " °C" ) );
}

void MainWindow::loadProfileDetails( const QString &profileId )
{
  if ( profileId.isEmpty() )
  {
    ++m_profileLoadGen;
    m_profileChanged = false;
    m_currentLoadedProfile.clear();
    updateButtonStates();
    return;
  }

  // Validate profile existence before mutating m_currentLoadedProfile/m_profileChanged
  // so unknown or temporary profile IDs never desynchronize state from the rendered form.
  if ( !m_profileManager )
  {
    return;
  }
  const auto objOpt = m_profileManager->profileObjectById( profileId );
  if ( !objOpt )
  {
    return;
  }

  // Increment generation counter so stale async replies from earlier clicks are discarded
  const quint64 loadGen = ++m_profileLoadGen;

  // Reset change flag when loading a new profile
  m_profileChanged = false;
  m_currentLoadedProfile = profileId;
  updateButtonStates();

  const QJsonObject &obj = *objOpt;
  const bool isActiveProfile = ( profileId == m_profileManager->activeProfileId() );
  const std::optional< bool > cachedAutoControlWC =
    ( m_initializing && isActiveProfile ) ? m_profileManager->activeAutoControlWC() : std::nullopt;
  if ( m_waterCoolerSupported && isActiveProfile && !m_initializing && m_UccdClient && m_UccdClient->isConnected() )
  {
    const quint64 wcAutoGen = ++m_wcAutoControlReadGen;
    readUccdAsync( this, QStringLiteral( "GetActiveProfileJSON" ), {},
      [this, loadGen, wcAutoGen]( std::optional< QVariant > value ) {
        if ( m_closing || !m_waterCoolerSupported || loadGen != m_profileLoadGen || wcAutoGen != m_wcAutoControlReadGen || m_profileChanged || m_saveOp.busy || !value
             || !m_profileManager || m_currentLoadedProfile != m_profileManager->activeProfileId() )
          return;
        const auto runtimeObj = QJsonDocument::fromJson( value->toString().toUtf8() ).object();
        const QString runtimeId = runtimeObj["id"].toString();
        if ( !runtimeId.isEmpty() && runtimeId != m_currentLoadedProfile )
          return;
        const auto runtimeFan = runtimeObj["fan"].toObject();
        if ( runtimeFan.contains( "autoControlWC" ) )
        {
          const bool autoControl = runtimeFan["autoControlWC"].toBool( true );
          if ( m_autoWaterControlCheckBox )
          {
            const QSignalBlocker blocked( m_autoWaterControlCheckBox );
            m_autoWaterControlCheckBox->setChecked( autoControl );
          }
          if ( m_fanControlTab )
            m_fanControlTab->setWaterCoolerAutoControl( autoControl );
        }
      } );
  }
  QString loadedFanProfile;
  bool fanProfileNotFound = false;
  QString missingFanProfile;
  QString loadedKeyboardProfile;
  bool keyboardProfileNotFound = false;
  QString missingKeyboardProfile;

  // Block signals while updating to avoid triggering slot updates or spurious dirty state
  {
  const QSignalBlocker bBrightness( m_brightnessSlider );
  const QSignalBlocker bSetBrightness( m_setBrightnessCheckBox );
  const QSignalBlocker bRefreshRate( m_profileRefreshRate );
  const QSignalBlocker bProfileFan( m_profileFanProfileCombo );
  const QSignalBlocker bTabFan( m_fanControlTab ? m_fanControlTab->fanProfileCombo() : nullptr );
  const QSignalBlocker bSameFan( m_sameFanSpeedCheckBox );
  const QSignalBlocker bAutoWc( m_autoWaterControlCheckBox );
  const QSignalBlocker bCpuCores( m_cpuCoresSlider );
  const QSignalBlocker bGovernor( m_governorCombo );
  const QSignalBlocker bEpp( m_eppCombo );
  const QSignalBlocker bHwpBoost( m_hwpDynamicBoostCheckBox );
  const QSignalBlocker bMinFreq( m_minFrequencySlider );
  const QSignalBlocker bMaxFreq( m_maxFrequencySlider );
  const QSignalBlocker bTdp1( m_odmPowerLimit1Slider );
  const QSignalBlocker bTdp2( m_odmPowerLimit2Slider );
  const QSignalBlocker bTdp3( m_odmPowerLimit3Slider );
  const QSignalBlocker bProfKb( m_profileKeyboardProfileCombo );
  const QSignalBlocker bKb( m_keyboardProfileCombo );
  const QSignalBlocker bLidKbd( m_profileLidOffKbd );
  const QSignalBlocker bLidWc( m_profileLidOffWcLed );
  const QSignalBlocker bLidAction( m_profileLidCloseAction );
  const QSignalBlocker bMains( m_mainsButton );
  const QSignalBlocker bTypeC( m_typeCButton );
  const QSignalBlocker bBattery( m_batteryButton );
  const QSignalBlocker bWcBtn( m_waterCoolerButton );
  const QSignalBlocker bDesc( m_descriptionEdit );

  // Load Display settings (nested in display object)
  const auto display = obj["display"].toObject();
  const int refreshHz = display["useRefRate"].toBool() ? display["refreshRate"].toInt() : 0;
  rebuildRefreshRateCombo( refreshHz );
  if ( m_profileLidCloseAction )
  {
    const QString lidAction = display.value( QStringLiteral( "lidCloseAction" ) ).toString();
    const int lidIdx = m_profileLidCloseAction->findData( lidAction );
    m_profileLidCloseAction->setCurrentIndex( lidIdx >= 0 ? lidIdx : 0 );
  }

  if ( m_brightnessSlider )
    m_brightnessSlider->setValue( 100 );
  if ( m_setBrightnessCheckBox )
    m_setBrightnessCheckBox->setChecked( false );
  if ( !display.isEmpty() )
  {
    if ( m_brightnessSlider && display.contains( "brightness" ) )
      m_brightnessSlider->setValue( display["brightness"].toInt( 100 ) );
    if ( m_setBrightnessCheckBox && display.contains( "useBrightness" ) )
      m_setBrightnessCheckBox->setChecked( display["useBrightness"].toBool( false ) );
  }

  // Load Fan Control settings (nested in fan object)

  // Load description
  if ( m_descriptionEdit )
    m_descriptionEdit->setPlainText( obj["description"].toString() );

  if ( m_profileFanProfileCombo && m_profileFanProfileCombo->count() > 0 )
    m_profileFanProfileCombo->setCurrentIndex( 0 );
  if ( m_sameFanSpeedCheckBox )
    m_sameFanSpeedCheckBox->setChecked( true );
  const bool defaultAutoControl = cachedAutoControlWC.value_or( true );
  if ( m_autoWaterControlCheckBox )
    m_autoWaterControlCheckBox->setChecked( defaultAutoControl );

  const bool fanTabBusy = isFanMutationBusy() || m_fanApplyOp.busy;
  if ( obj.contains( "fan" ) && obj["fan"].isObject() )
  {
    QJsonObject fanObj = obj["fan"].toObject();


    if ( fanObj.contains( "fanProfile" ) )
    {
      const QString fanProfileRef = fanObj["fanProfile"].toString( "fan-balanced" );
      const QString resolvedId = m_profileManager->resolveFanProfileId( fanProfileRef );
      const int idx = m_profileFanProfileCombo->findData( resolvedId );
      if ( idx >= 0 )
      {
        m_profileFanProfileCombo->setCurrentIndex( idx );
        if ( !fanTabBusy )
        {
          const int tabIdx = m_fanControlTab->fanProfileCombo()->findData( resolvedId );
          if ( tabIdx >= 0 )
          {
            m_fanControlTab->fanProfileCombo()->setCurrentIndex( tabIdx );
            loadedFanProfile = m_profileFanProfileCombo->itemData( idx ).toString();
          }
        }
      }
      else
      {
        // Do not silently save the first built-in over a missing or ambiguous reference.
        m_profileFanProfileCombo->setPlaceholderText( tr( "Fan profile unavailable" ) );
        m_profileFanProfileCombo->setCurrentIndex( -1 );
        fanProfileNotFound = true;
        missingFanProfile = fanProfileRef;
      }
    }

    // Load sameSpeed from profile (default true)
    if ( fanObj.contains( "sameSpeed" ) )
      m_sameFanSpeedCheckBox->setChecked( fanObj["sameSpeed"].toBool( true ) );
    else
      m_sameFanSpeedCheckBox->setChecked( true );

    const bool autoControl = cachedAutoControlWC.value_or(
      fanObj.contains( "autoControlWC" ) ? fanObj["autoControlWC"].toBool( true ) : true );
    m_autoWaterControlCheckBox->setChecked( autoControl );

    // Track the loaded profile's enableWaterCooler value separately so viewing an inactive profile
    // never mutates live water-cooler controls or gets clobbered by live daemon state.
    const bool profileWcEnable = fanObj["enableWaterCooler"].toBool( true );
    m_loadedProfileWaterCoolerEnabled = profileWcEnable;
    const bool isActiveProfile = !m_profileManager || m_profileManager->activeProfileId().isEmpty()
                                 || profileId == m_profileManager->activeProfileId();
    if ( isActiveProfile )
    {
      if ( !( m_fanControlTab && m_fanControlTab->isWaterCoolerEnableBusy() ) )
      {
        if ( m_fanControlTab )
          m_fanControlTab->setWaterCoolerEnabled( profileWcEnable );
        if ( m_dashboardTab )
          m_dashboardTab->setWaterCoolerEnabled( profileWcEnable );
      }
      if ( m_waterCoolerSupported && m_UccdClient && m_UccdClient->isConnected() )
      {
        const quint64 wcGen = ++m_wcEnableReadGen;
        readUccdAsync( this, QStringLiteral( "IsWaterCoolerEnabled" ), {},
          [this, loadGen, wcGen, profileId]( std::optional< QVariant > value ) {
            if ( m_closing || loadGen != m_profileLoadGen || wcGen != m_wcEnableReadGen || !value )
              return;
            if ( m_profileManager && !m_profileManager->activeProfileId().isEmpty()
                 && profileId != m_profileManager->activeProfileId() )
              return;
            if ( m_fanControlTab && m_fanControlTab->isWaterCoolerEnableBusy() )
              return;
            const bool wcEnable = value->toBool();
            m_loadedProfileWaterCoolerEnabled = wcEnable;
            if ( m_fanControlTab )
              m_fanControlTab->setWaterCoolerEnabled( wcEnable );
            if ( m_dashboardTab )
              m_dashboardTab->setWaterCoolerEnabled( wcEnable );
          } );
      }
    }
  }
  else
  {
    m_loadedProfileWaterCoolerEnabled = true;
    const bool isActiveProfile = !m_profileManager || m_profileManager->activeProfileId().isEmpty()
                                 || profileId == m_profileManager->activeProfileId();
    if ( isActiveProfile && !( m_fanControlTab && m_fanControlTab->isWaterCoolerEnableBusy() ) )
    {
      if ( m_fanControlTab )
        m_fanControlTab->setWaterCoolerEnabled( true );
      if ( m_dashboardTab )
        m_dashboardTab->setWaterCoolerEnabled( true );
    }
    if ( cachedAutoControlWC.has_value() )
    {
      if ( m_autoWaterControlCheckBox )
        m_autoWaterControlCheckBox->setChecked( *cachedAutoControlWC );
    }
  }

  // Load CPU settings (nested in cpu object)
  m_cpuCoreSelection->setProfile(obj["cpu"].toObject());

  // Reset CPU sliders to safe defaults before reading the profile's cpu section
  // so missing keys in incomplete JSON do not retain values from a previous profile.
  if ( m_cpuCoresSlider )
    m_cpuCoresSlider->setValue( m_cpuCoresSlider->maximum() );
  if ( m_minFrequencySlider )
  {
    m_minFrequencySlider->setMinimum( m_cpuMinFreqKHz );
    m_minFrequencySlider->setMaximum( m_cpuMaxFreqKHz );
    m_minFrequencySlider->setValue( m_cpuMinFreqKHz );
  }
  if ( m_maxFrequencySlider )
  {
    m_maxFrequencySlider->setMinimum( m_cpuMinFreqKHz );
    m_maxFrequencySlider->setMaximum( m_cpuMaxFreqKHz );
    m_maxFrequencySlider->setValue( m_cpuMaxFreqKHz );
  }
  if ( m_governorCombo && m_governorCombo->count() > 0 )
    m_governorCombo->setCurrentIndex( 0 );
  if ( m_eppCombo && m_eppCombo->count() > 0 )
    m_eppCombo->setCurrentIndex( 0 );

  if ( obj.contains( "cpu" ) && obj["cpu"].isObject() )
  {
    QJsonObject cpuObj = obj["cpu"].toObject();


    if ( cpuObj.contains( "onlineCores" ) )
      m_cpuCoresSlider->setValue(cpuObj["onlineCores"].toInt(-1)>0 ? cpuObj["onlineCores"].toInt() : m_cpuCoresSlider->maximum());
    if(cpuObj["enabledCores"].isArray()) m_cpuCoresSlider->setValue(cpuObj["enabledCores"].toArray().size());

    if ( cpuObj.contains( "governor" ) )
    {
      if ( int index = m_governorCombo->findData( cpuObj["governor"].toString() ); index >= 0 )
        m_governorCombo->setCurrentIndex( index );
      else
        m_governorCombo->setCurrentIndex( 0 ); // default to first
    }
    if ( m_governorCombo && m_governorCombo->count() == 0 && !m_closing && m_UccdClient && m_UccdClient->isConnected() )
      populateGovernorCombo();

    if ( cpuObj.contains( "energyPerformancePreference" ) && m_eppCombo )
    {
      if ( int index = m_eppCombo->findData( cpuObj["energyPerformancePreference"].toString() ); index >= 0 )
        m_eppCombo->setCurrentIndex( index );
      else
        m_eppCombo->setCurrentIndex( 0 );
    }
    if ( m_eppCombo && m_eppCombo->count() == 0 && !m_closing && m_UccdClient && m_UccdClient->isConnected() )
      populateEppCombo();

    if ( !m_cpuFreqLimitsLoaded && !m_capabilitiesInFlight && m_UccdClient && m_UccdClient->isConnected() )
    {
      const int reqMinKHz = cpuObj.contains( "scalingMinFrequency" ) ? cpuObj["scalingMinFrequency"].toInt( -1 ) : -1;
      const int reqMaxKHz = cpuObj.contains( "scalingMaxFrequency" ) ? cpuObj["scalingMaxFrequency"].toInt( -1 ) : -1;
      readUccdAsync( this, QStringLiteral( "GetCpuFrequencyLimitsJSON" ), {},
        [this, loadGen, reqMinKHz, reqMaxKHz]( std::optional< QVariant > value ) {
          if ( m_closing || loadGen != m_profileLoadGen || !m_UccdClient || !m_UccdClient->isConnected() || !value )
            return;
          int minKHz = 0;
          int maxKHz = 0;
          if ( !parseValidCpuFrequencyLimits( value->toString(), minKHz, maxKHz ) )
            return;
          m_cpuMinFreqKHz = minKHz;
          m_cpuMaxFreqKHz = maxKHz;
          m_cpuFreqLimitsLoaded = true;
          if ( m_minFrequencySlider && m_maxFrequencySlider )
          {
            const QSignalBlocker bMin( m_minFrequencySlider );
            const QSignalBlocker bMax( m_maxFrequencySlider );
            m_minFrequencySlider->setMinimum( m_cpuMinFreqKHz );
            m_minFrequencySlider->setMaximum( m_cpuMaxFreqKHz );
            m_maxFrequencySlider->setMinimum( m_cpuMinFreqKHz );
            m_maxFrequencySlider->setMaximum( m_cpuMaxFreqKHz );
            if ( !m_profileChanged && !m_saveOp.busy )
            {
              const int targetMin = reqMinKHz > 0
                ? std::clamp( reqMinKHz, m_cpuMinFreqKHz, m_cpuMaxFreqKHz )
                : m_cpuMinFreqKHz;
              int targetMax = reqMaxKHz > 0
                ? std::clamp( reqMaxKHz, m_cpuMinFreqKHz, m_cpuMaxFreqKHz )
                : m_cpuMaxFreqKHz;
              if ( targetMax < targetMin )
                targetMax = targetMin;
              m_minFrequencySlider->setValue( targetMin );
              m_maxFrequencySlider->setValue( targetMax );
            }
            else if ( m_maxFrequencySlider->value() < m_minFrequencySlider->value() )
            {
              m_maxFrequencySlider->setValue( m_minFrequencySlider->value() );
            }
            if ( m_minFrequencyValue )
              m_minFrequencyValue->setText( formatFreqGHz( m_minFrequencySlider->value() ) );
            if ( m_maxFrequencyValue )
              m_maxFrequencyValue->setText( formatFreqGHz( m_maxFrequencySlider->value() ) );
          }
        } );
    }

    // Load frequency values in kHz (treat <= 0 sentinels as hardware min/max bounds)
    if ( m_minFrequencySlider && m_maxFrequencySlider )
    {
      const int minBound = std::min( m_cpuMinFreqKHz, m_cpuMaxFreqKHz );
      const int maxBound = std::max( m_cpuMinFreqKHz, m_cpuMaxFreqKHz );
      int targetMin = minBound;
      int targetMax = maxBound;
      if ( cpuObj.contains( "scalingMinFrequency" ) )
      {
        const int requestedKHz = cpuObj["scalingMinFrequency"].toInt( -1 );
        targetMin = requestedKHz > 0 ? std::clamp( requestedKHz, minBound, maxBound ) : minBound;
      }
      if ( cpuObj.contains( "scalingMaxFrequency" ) )
      {
        const int requestedKHz = cpuObj["scalingMaxFrequency"].toInt( -1 );
        targetMax = requestedKHz > 0 ? std::clamp( requestedKHz, minBound, maxBound ) : maxBound;
      }
      if ( targetMax < targetMin )
        targetMax = targetMin;
      m_minFrequencySlider->setValue( targetMin );
      m_maxFrequencySlider->setValue( targetMax );
    }

    if ( m_hwpDynamicBoostCheckBox )
      m_hwpDynamicBoostCheckBox->setChecked( cpuObj["hwpDynamicBoost"].toBool( false ) );

    if ( m_cpuMaxTempCheckBox && m_cpuMaxTempSlider )
    {
      const QSignalBlocker bCheck( m_cpuMaxTempCheckBox );
      const QSignalBlocker bSlider( m_cpuMaxTempSlider );
      m_cpuMaxTempSlider->setMinimum( m_tccMinC );
      m_cpuMaxTempSlider->setMaximum( m_tccMaxC );
      const double rawMaxTempC = cpuObj.value( "maxTempC" ).toDouble();
      if ( cpuObj.contains( "maxTempC" ) && cpuObj.value( "maxTempC" ).isDouble()
           && std::isfinite( rawMaxTempC ) && rawMaxTempC >= 0.5 )
      {
        const double boundedMaxTempC = std::clamp(
            rawMaxTempC, static_cast<double>( m_tccMinC ), static_cast<double>( m_tccMaxC ) );
        const int clamped = std::clamp( qRound( boundedMaxTempC ), m_tccMinC, m_tccMaxC );
        m_cpuMaxTempCheckBox->setChecked( true );
        m_cpuMaxTempSlider->setValue( clamped );
      }
      else
      {
        m_cpuMaxTempCheckBox->setChecked( false );
        m_cpuMaxTempSlider->setValue( m_tccMaxC );
      }
      onCpuMaxTempChanged( m_cpuMaxTempSlider->value() );
    }
  }
  else
  {
    if ( m_hwpDynamicBoostCheckBox )
      m_hwpDynamicBoostCheckBox->setChecked( false );

    if ( m_cpuMaxTempCheckBox && m_cpuMaxTempSlider )
    {
      const QSignalBlocker bCheck( m_cpuMaxTempCheckBox );
      const QSignalBlocker bSlider( m_cpuMaxTempSlider );
      m_cpuMaxTempSlider->setMinimum( m_tccMinC );
      m_cpuMaxTempSlider->setMaximum( m_tccMaxC );
      m_cpuMaxTempCheckBox->setChecked( false );
      m_cpuMaxTempSlider->setValue( m_tccMaxC );
      onCpuMaxTempChanged( m_cpuMaxTempSlider->value() );
    }
  }

  // Load ODM Power Limits (TDP) settings (nested in odmPowerLimits object)
  // First, set slider ranges from hardware limits
  const std::vector< int > hardwareLimits = m_profileManager
    ? m_profileManager->getHardwarePowerLimits()
    : std::vector< int >{};
  QSlider *const tdpSliders[3] = {
    m_odmPowerLimit1Slider,
    m_odmPowerLimit2Slider,
    m_odmPowerLimit3Slider
  };
  for ( std::size_t i = 0; i < 3; ++i )
  {
    if ( !tdpSliders[i] )
      continue;
    if ( i < hardwareLimits.size() && hardwareLimits[i] > 0 )
      tdpSliders[i]->setMaximum( std::clamp( hardwareLimits[i], 1, 500 ) );
    tdpSliders[i]->setValue( 0 );
  }

  if ( obj.contains( "odmPowerLimits" ) && obj["odmPowerLimits"].isObject() )
  {
    const QJsonObject odmLimitsObj = obj["odmPowerLimits"].toObject();
    if ( odmLimitsObj.contains( "tdpValues" ) && odmLimitsObj["tdpValues"].isArray() )
    {
      const QJsonArray tdpArray = odmLimitsObj["tdpValues"].toArray();
      const int count = std::min< int >( tdpArray.size(), 3 );
      for ( int i = 0; i < count; ++i )
      {
        if ( !tdpSliders[i] )
          continue;
        const int val = tdpArray[i].toInt( 0 );
        tdpSliders[i]->setValue( val > 0 ? val : 0 );
      }
    }
  }
  // Load GPU Power (cTGP) setting using cached startup capabilities (no sync D-Bus calls)
  updateCtgpVisibility();
  int defaultPower = 0;
  int maxPower = 0;
  if ( m_ctgpSlider && hasValidCtgpRange( defaultPower, maxPower ) )
  {
    const int sliderMin = std::max( 0, defaultPower - 50 );
    const int sliderMax = std::min( maxPower, defaultPower + 100 );
    const int ctgpOffset = std::clamp( obj.value( "nvidiaCTGPOffset" ).toInt( 0 ), -50, 100 );

    m_ctgpSlider->blockSignals( true );
    m_ctgpSlider->setMinimum( sliderMin );
    m_ctgpSlider->setMaximum( sliderMax );
    m_ctgpSlider->setValue( std::clamp( defaultPower + ctgpOffset, sliderMin, sliderMax ) );
    m_ctgpSlider->blockSignals( false );
    m_ctgpValueLabel->setText( QString::number( m_ctgpSlider->value() ) + " W" );
  }

  // Load Keyboard settings - reset to default before checking embedded keyboard profile name
  if ( m_profileKeyboardProfileCombo && m_profileKeyboardProfileCombo->count() > 0 )
    m_profileKeyboardProfileCombo->setCurrentIndex( 0 );
  if ( obj.contains( "selectedKeyboardProfile" ) )
  {
    const QString keyboardProfileId = obj["selectedKeyboardProfile"].toString();
    const int idx = m_profileKeyboardProfileCombo->findData( keyboardProfileId );
    if ( idx >= 0 )
    {
      m_profileKeyboardProfileCombo->setCurrentIndex( idx );
      if ( m_keyboardProfileCombo && !m_keyboardProfileDirty && !m_keyboardMutationOp.busy )
      {
        const int kbIdx = m_keyboardProfileCombo->findData( keyboardProfileId );
        if ( kbIdx >= 0 )
          m_keyboardProfileCombo->setCurrentIndex( kbIdx );
      }
      loadedKeyboardProfile = m_profileKeyboardProfileCombo->itemData( idx ).toString();
    }
    else
    {
      // Referenced keyboard profile was not found
      keyboardProfileNotFound = true;
      missingKeyboardProfile = keyboardProfileId;
    }
  }
  // Keyboard brightness and colors are managed by the keyboard profile system
  // (via selectedKeyboardProfile), not directly from system profile data.
  // "keyboard" object in profiles is ignored to avoid overriding
  // the hardware brightness with stale saved values.

  // Load per-profile lid lighting toggles with cached global powerDevices.lid defaults
  const auto lidObj = obj.value( "lid" ).toObject();
  const bool hasKbdOverride = lidObj.contains( "turnOffKeyboardBacklightOnLidClose" );
  const bool hasWcOverride = lidObj.contains( "turnOffWaterCoolerLedOnLidClose" );
  if ( m_profileLidOffKbd )
    m_profileLidOffKbd->setChecked( hasKbdOverride
                                     ? lidObj.value( "turnOffKeyboardBacklightOnLidClose" ).toBool( m_cachedDefaultLidOffKbd )
                                     : m_cachedDefaultLidOffKbd );
  if ( m_profileLidOffWcLed )
    m_profileLidOffWcLed->setChecked( hasWcOverride
                                       ? lidObj.value( "turnOffWaterCoolerLedOnLidClose" ).toBool( m_cachedDefaultLidOffWcLed )
                                       : m_cachedDefaultLidOffWcLed );
  if ( !m_lidDefaultsLoaded && !m_capabilitiesInFlight && ( !hasKbdOverride || !hasWcOverride ) && m_UccdClient && m_UccdClient->isConnected() )
  {
    readUccdAsync( this, QStringLiteral( "GetPowerDeviceSettingsJSON" ), {},
      [this, loadGen, hasKbdOverride, hasWcOverride]( std::optional< QVariant > value ) {
        if ( m_closing || loadGen != m_profileLoadGen || !m_UccdClient || !m_UccdClient->isConnected() || !value )
          return;
        const auto pdDoc = QJsonDocument::fromJson( value->toString().toUtf8() );
        if ( !pdDoc.isObject() || pdDoc.object().isEmpty() )
          return;
        const auto pdLid = pdDoc.object().value( "lid" ).toObject();
        if ( pdLid.contains( "turnOffKeyboardBacklightOnLidClose" ) )
          m_cachedDefaultLidOffKbd = pdLid.value( "turnOffKeyboardBacklightOnLidClose" ).toBool( true );
        if ( pdLid.contains( "turnOffWaterCoolerLedOnLidClose" ) )
          m_cachedDefaultLidOffWcLed = pdLid.value( "turnOffWaterCoolerLedOnLidClose" ).toBool( false );
        m_lidDefaultsLoaded = true;
        if ( m_profileChanged || m_saveOp.busy )
          return;
        if ( m_profileLidOffKbd && !hasKbdOverride )
        {
          const QSignalBlocker b( m_profileLidOffKbd );
          m_profileLidOffKbd->setChecked( m_cachedDefaultLidOffKbd );
        }
        if ( m_profileLidOffWcLed && !hasWcOverride )
        {
          const QSignalBlocker b( m_profileLidOffWcLed );
          m_profileLidOffWcLed->setChecked( m_cachedDefaultLidOffWcLed );
        }
      } );
  }

  // Load power state activation settings from cached stateMap (no blocking D-Bus read)
  const QJsonObject &stateMap = m_profileManager->stateMap();
  const bool mainsAssigned = !stateMap.isEmpty() && stateMap["power_ac"].toString() == profileId;
  const bool typeCAssigned = !stateMap.isEmpty() && stateMap["power_type_c"].toString() == profileId;
  const bool batteryAssigned = !stateMap.isEmpty() && stateMap["power_bat"].toString() == profileId;
  const bool wcAssigned = !stateMap.isEmpty() && stateMap["power_wc"].toString() == profileId;

  if ( m_mainsButton ) m_mainsButton->setChecked( mainsAssigned );
  if ( m_typeCButton ) m_typeCButton->setChecked( typeCAssigned );
  if ( m_batteryButton ) m_batteryButton->setChecked( batteryAssigned );
  if ( m_waterCoolerButton ) m_waterCoolerButton->setChecked( wcAssigned );

  } // QSignalBlockers release here

  // Set initial auto control state for water cooler only when viewing the active profile
  const bool isActiveForLiveWc = !m_profileManager || m_profileManager->activeProfileId().isEmpty()
                                 || profileId == m_profileManager->activeProfileId();
  if ( isActiveForLiveWc && m_fanControlTab && m_autoWaterControlCheckBox )
    m_fanControlTab->setWaterCoolerAutoControl( m_autoWaterControlCheckBox->isChecked() );

  // Trigger label updates by calling the slots directly
  onBrightnessSliderChanged( m_brightnessSlider->value() );
  onCpuCoresChanged( m_cpuCoresSlider->value() );
  if ( m_minFrequencyValue && m_minFrequencySlider )
    m_minFrequencyValue->setText( formatFreqGHz( m_minFrequencySlider->value() ) );
  onMaxFrequencyChanged( m_maxFrequencySlider->value() );
  onODMPowerLimit1Changed( m_odmPowerLimit1Slider->value() );
  onODMPowerLimit2Changed( m_odmPowerLimit2Slider->value() );
  onODMPowerLimit3Changed( m_odmPowerLimit3Slider->value() );
  // Trigger fan profile change if one was loaded (loads fan curve data for display only).
  // If the system profile's fan profile was filtered out (e.g., air-only profile in Watercool mode),
  // fall back to the active FanControlTab combo entry so editors stay in sync after reloadFanProfiles(false).
  if ( !isFanMutationBusy() && !m_fanApplyOp.busy )
  {
    if ( loadedFanProfile.isEmpty() && m_fanControlTab && m_fanControlTab->fanProfileCombo() &&
         m_fanControlTab->fanProfileCombo()->count() > 0 )
    {
      loadedFanProfile = m_fanControlTab->fanProfileCombo()->currentData().toString();
    }
    if ( !loadedFanProfile.isEmpty() )
    {
      onFanProfileChanged( loadedFanProfile );
    }
  }

  // Load keyboard profile for display only - must NOT write to hardware.
  // onKeyboardProfileChanged() pushes states to the daemon, which would revert
  // live changes made by the tray applet while the GUI was not running.
  // Use updateKeyboardEditorFromProfile() which only updates the UI widgets.
  if ( loadedKeyboardProfile.isEmpty() && m_keyboardProfileCombo->count() > 0 )
    loadedKeyboardProfile = m_keyboardProfileCombo->currentData().toString();

  if ( !loadedKeyboardProfile.isEmpty() )
    updateKeyboardEditorFromProfile( loadedKeyboardProfile );


  // Enable/disable editing widgets based on whether profile is custom
  const bool isCustom = m_profileManager ? m_profileManager->isCustomProfile( profileId ) : false;
  updateProfileEditingWidgets( isCustom );
  m_profileChanged = false;
  updateButtonStates();

  // Warn user non-blockingly if any referenced subprofiles were missing
  if ( fanProfileNotFound || keyboardProfileNotFound )
  {
    QStringList missingParts;
    if ( keyboardProfileNotFound )
      missingParts << QString( "keyboard '%1'" ).arg( missingKeyboardProfile );
    if ( fanProfileNotFound )
      missingParts << QString( "fan '%1'" ).arg( missingFanProfile );
    const QString summary = tr( "Profile '%1' has unavailable subprofiles (%2)." )
                              .arg( m_profileCombo->currentText(), missingParts.join( QStringLiteral( ", " ) ) );
    qWarning() << summary;
    if ( !m_resumingFromSleep )
      statusBar()->showMessage( summary, 5000 );
  }

}

void MainWindow::updateProfileEditingWidgets( bool isCustom )
{
  // Enable/disable editing widgets based on whether profile is custom and writable
  const bool editable = isCustom && !readOnlyPreview;

  // Description edit
  if ( m_descriptionEdit ) {
    m_descriptionEdit->setEnabled( editable );
    m_descriptionEdit->setReadOnly( !editable );
  }

  // Profile combo - allow renaming only for custom profiles outside read-only preview
  if ( m_profileCombo && m_profileCombo->lineEdit() ) {
    m_profileCombo->lineEdit()->setReadOnly( !editable );
  }

  // Auto-activate buttons (enabled for power state assignment outside read-only preview)
  if ( m_mainsButton ) m_mainsButton->setEnabled( !readOnlyPreview );
  if ( m_typeCButton ) m_typeCButton->setEnabled( !readOnlyPreview );
  if ( m_batteryButton ) m_batteryButton->setEnabled( !readOnlyPreview );
  if ( m_waterCoolerButton ) m_waterCoolerButton->setEnabled( !readOnlyPreview );

  // Display controls
  if ( m_setBrightnessCheckBox ) m_setBrightnessCheckBox->setEnabled( editable );
  if ( m_profileRefreshRate ) m_profileRefreshRate->setEnabled( editable );
  if ( m_brightnessSlider ) m_brightnessSlider->setEnabled( editable );

  // Fan controls
  if ( m_profileFanProfileCombo ) m_profileFanProfileCombo->setEnabled( editable );
  if ( m_sameFanSpeedCheckBox ) m_sameFanSpeedCheckBox->setEnabled( editable );
  if ( m_autoWaterControlCheckBox ) m_autoWaterControlCheckBox->setEnabled( editable );

  // CPU controls
  if ( m_cpuCoresSlider ) m_cpuCoresSlider->setEnabled( editable && ( !m_cpuCoreSelection || !m_cpuCoreSelection->individual() ) );
  if ( m_cpuCoreSelection ) m_cpuCoreSelection->setEditable( editable );
  if ( m_governorCombo ) m_governorCombo->setEnabled( editable );
  if ( m_eppCombo ) m_eppCombo->setEnabled( editable );
  if ( m_minFrequencySlider ) m_minFrequencySlider->setEnabled( editable );
  if ( m_maxFrequencySlider ) m_maxFrequencySlider->setEnabled( editable );
  if ( m_hwpDynamicBoostCheckBox ) m_hwpDynamicBoostCheckBox->setEnabled( editable );
  if ( m_cpuMaxTempCheckBox ) m_cpuMaxTempCheckBox->setEnabled( editable && m_tccSupported );
  if ( m_cpuMaxTempSlider )
    m_cpuMaxTempSlider->setEnabled( editable && m_tccSupported && m_cpuMaxTempCheckBox && m_cpuMaxTempCheckBox->isChecked() );

  // Keyboard profile and per-profile lid lighting
  if ( m_profileKeyboardProfileCombo ) m_profileKeyboardProfileCombo->setEnabled( editable );
  if ( m_profileLidOffKbd ) m_profileLidOffKbd->setEnabled( editable );
  if ( m_profileLidOffWcLed ) m_profileLidOffWcLed->setEnabled( editable );
  if ( m_profileLidCloseAction ) m_profileLidCloseAction->setEnabled( editable );

  // ODM Power controls
  if ( m_odmPowerLimit1Slider ) m_odmPowerLimit1Slider->setEnabled( editable );
  if ( m_odmPowerLimit2Slider ) m_odmPowerLimit2Slider->setEnabled( editable );
  if ( m_odmPowerLimit3Slider ) m_odmPowerLimit3Slider->setEnabled( editable );

  // GPU Power (cTGP) slider
  int ctgpDefault = 0;
  int ctgpMax = 0;
  if ( m_ctgpSlider ) m_ctgpSlider->setEnabled( editable && hasValidCtgpRange( ctgpDefault, ctgpMax ) );
}

void MainWindow::applyWaterCoolerSupported( bool supported )
{
  const bool becameSupported = supported && !m_waterCoolerSupported;
  m_waterCoolerSupported = supported;
  if ( !supported )
    ++m_wcAutoControlReadGen;
  if ( m_systemMonitor )
    m_systemMonitor->setWaterCoolerSupported( supported );
  if ( m_fanControlTab )
  {
    if ( !supported )
      m_fanControlTab->setWaterCoolerMode( false );
    m_fanControlTab->setWaterCoolerSupported( supported );
  }
  if ( auto *navigation = findChild< QListWidget * >( QStringLiteral( "navigation" ) );
       navigation && navigation->count() > 3 )
  {
    auto *item = navigation->item( 3 );
    if ( supported )
    {
      item->setFlags( item->flags() | Qt::ItemIsEnabled );
      item->setToolTip( QString() );
    }
    else
    {
      item->setFlags( item->flags() & ~Qt::ItemIsEnabled );
      item->setToolTip( QStringLiteral( "Water cooling is not supported by this device." ) );
      if ( navigation->currentRow() == 3 )
        navigation->setCurrentRow( 0 );
    }
  }
  if ( m_waterCoolerStatusBarLabel )
  {
    if ( auto *row = m_waterCoolerStatusBarLabel->parentWidget() )
      row->setVisible( supported );
  }
  if ( m_waterCoolerButton )
    m_waterCoolerButton->setVisible( supported );
  if ( m_autoWaterControlLabel )
    m_autoWaterControlLabel->setVisible( supported );
  if ( m_autoWaterControlCheckBox )
    m_autoWaterControlCheckBox->setVisible( supported );
  if ( m_dashboardTab )
  {
    m_dashboardTab->setWaterCoolerSupported( supported );
    if ( supported )
      m_dashboardTab->refreshWaterCoolerStatus();
  }
  if ( becameSupported && !m_initializing && !m_profileChanged && !m_saveOp.busy
       && m_profileManager && !m_currentLoadedProfile.isEmpty()
       && m_currentLoadedProfile == m_profileManager->activeProfileId()
       && m_UccdClient && m_UccdClient->isConnected() )
  {
    const quint64 loadGen = m_profileLoadGen;
    const quint64 wcAutoGen = ++m_wcAutoControlReadGen;
    readUccdAsync( this, QStringLiteral( "GetActiveProfileJSON" ), {},
      [this, loadGen, wcAutoGen]( std::optional< QVariant > value ) {
        if ( m_closing || !m_waterCoolerSupported || loadGen != m_profileLoadGen || wcAutoGen != m_wcAutoControlReadGen || m_profileChanged || m_saveOp.busy || !value
             || !m_profileManager || m_currentLoadedProfile != m_profileManager->activeProfileId() )
          return;
        const auto runtimeObj = QJsonDocument::fromJson( value->toString().toUtf8() ).object();
        const QString runtimeId = runtimeObj["id"].toString();
        if ( !runtimeId.isEmpty() && runtimeId != m_currentLoadedProfile )
          return;
        const auto runtimeFan = runtimeObj["fan"].toObject();
        if ( runtimeFan.contains( "autoControlWC" ) )
        {
          const bool autoControl = runtimeFan["autoControlWC"].toBool( true );
          if ( m_autoWaterControlCheckBox )
          {
            const QSignalBlocker blocked( m_autoWaterControlCheckBox );
            m_autoWaterControlCheckBox->setChecked( autoControl );
          }
          if ( m_fanControlTab )
            m_fanControlTab->setWaterCoolerAutoControl( autoControl );
        }
      } );
  }
}

void MainWindow::applyHwpDynamicBoostSupported( bool supported )
{
  m_hwpDynamicBoostSupported = supported;
  if ( m_hwpDynamicBoostLabel )
    m_hwpDynamicBoostLabel->setVisible( supported );
  if ( m_hwpDynamicBoostCheckBox )
  {
    m_hwpDynamicBoostCheckBox->setVisible( supported );
    if ( supported && !m_profileChanged && !m_saveOp.busy && !m_currentLoadedProfile.isEmpty() && m_profileManager )
    {
      const auto profObj = m_profileManager->profileObjectById( m_currentLoadedProfile );
      const QJsonObject cpuObj = profObj ? profObj->value( "cpu" ).toObject() : QJsonObject();
      const QSignalBlocker bHwp( m_hwpDynamicBoostCheckBox );
      m_hwpDynamicBoostCheckBox->setChecked( cpuObj["hwpDynamicBoost"].toBool( false ) );
    }
  }
}

void MainWindow::applyTccCapabilities( bool supported, int minC, int maxC )
{
  m_tccSupported = supported;
  if ( minC > 0 && maxC >= minC )
  {
    m_tccMinC = minC;
    m_tccMaxC = maxC;
  }
  else
  {
    m_tccMinC = 80;
    m_tccMaxC = 105;
  }
  if ( m_cpuMaxTempLabel )
    m_cpuMaxTempLabel->setVisible( m_tccSupported );
  if ( m_cpuMaxTempRow )
    m_cpuMaxTempRow->setVisible( m_tccSupported );
  if ( m_cpuMaxTempCheckBox && m_cpuMaxTempSlider )
  {
    const QSignalBlocker bCheck( m_cpuMaxTempCheckBox );
    const QSignalBlocker bSlider( m_cpuMaxTempSlider );
    m_cpuMaxTempSlider->setMinimum( m_tccMinC );
    m_cpuMaxTempSlider->setMaximum( m_tccMaxC );
    if ( !m_profileChanged && !m_saveOp.busy && !m_currentLoadedProfile.isEmpty() && m_profileManager )
    {
      const auto profObj = m_profileManager->profileObjectById( m_currentLoadedProfile );
      const QJsonObject cpuObj = profObj ? profObj->value( "cpu" ).toObject() : QJsonObject();
      const double rawMaxTempC = cpuObj.value( "maxTempC" ).toDouble();
      if ( cpuObj.contains( "maxTempC" ) && cpuObj.value( "maxTempC" ).isDouble()
           && std::isfinite( rawMaxTempC ) && rawMaxTempC >= 0.5 )
      {
        const double boundedMaxTempC = std::clamp(
            rawMaxTempC, static_cast<double>( m_tccMinC ), static_cast<double>( m_tccMaxC ) );
        const int clamped = std::clamp( qRound( boundedMaxTempC ), m_tccMinC, m_tccMaxC );
        m_cpuMaxTempCheckBox->setChecked( true );
        m_cpuMaxTempSlider->setValue( clamped );
      }
      else
      {
        m_cpuMaxTempCheckBox->setChecked( false );
        m_cpuMaxTempSlider->setValue( m_tccMaxC );
      }
    }
    else
    {
      m_cpuMaxTempSlider->setValue( std::clamp( m_cpuMaxTempSlider->value(), m_tccMinC, m_tccMaxC ) );
    }
    const bool isCustom = m_profileManager && !m_currentLoadedProfile.isEmpty()
                          && m_profileManager->isCustomProfile( m_currentLoadedProfile );
    m_cpuMaxTempCheckBox->setEnabled( isCustom && !readOnlyPreview && m_tccSupported );
    m_cpuMaxTempSlider->setEnabled( isCustom && !readOnlyPreview && m_tccSupported && m_cpuMaxTempCheckBox->isChecked() );
    onCpuMaxTempChanged( m_cpuMaxTempSlider->value() );
  }
}

void MainWindow::fetchStartupCapabilities()
{
  const quint64 gen = ++m_capabilitiesGen;
  m_capabilitiesInFlight = false;
  m_cTGPAdjustmentSupported = false;
  m_nvidiaPowerCtrlAvailable = false;
  m_gpuDefaultPowerLimit = 0;
  m_gpuMaxPowerLimit = 0;
  if ( !m_UccdClient || !m_UccdClient->isConnected() )
  {
    applyWaterCoolerSupported( false );
    applyHwpDynamicBoostSupported( false );
    applyTccCapabilities( false, 80, 105 );
    updateCtgpVisibility();
    return;
  }

  // Route all startup capability queries through readUccdBatch (kMaxBatchInFlight = 4)
  // so startup never fires an unthrottled D-Bus burst against uccd's per-sender Polkit cap.
  QStringList capabilityMethods = {
    QStringLiteral( "GetWaterCoolerSupported" ),
    QStringLiteral( "GetWaterCoolerAvailable" ),
    QStringLiteral( "GetHwpDynamicBoostSupported" ),
    QStringLiteral( "GetCTGPAdjustmentSupported" ),
    QStringLiteral( "GetNVIDIAPowerCTRLAvailable" ),
    QStringLiteral( "GetNVIDIAPowerCTRLDefaultPowerLimit" ),
    QStringLiteral( "GetNVIDIAPowerCTRLMaxPowerLimit" ),
    QStringLiteral( "GetDisplayModesJSON" ),
    QStringLiteral( "GetCpuFrequencyLimitsJSON" ),
    QStringLiteral( "GetCpuCoreCount" ),
    QStringLiteral( "GetPowerDeviceSettingsJSON" )
  };
  if ( !m_systemInfoLoaded )
    capabilityMethods.append( QStringLiteral( "GetSystemInfoJSON" ) );

  refreshModeButtonAction();
  refreshMuxState();
  refreshLightbarPowerLimit();

  m_capabilitiesInFlight = true;
  readUccdBatch( this, capabilityMethods, [this, gen]( const QVariantMap &values ) {
    if ( gen == m_capabilitiesGen )
      m_capabilitiesInFlight = false;
    if ( m_closing || gen != m_capabilitiesGen || !m_UccdClient || !m_UccdClient->isConnected() )
      return;

    if ( values.contains( QStringLiteral( "GetWaterCoolerSupported" ) )
         || values.contains( QStringLiteral( "GetWaterCoolerAvailable" ) ) )
    {
      const bool wcSupported = values.value( QStringLiteral( "GetWaterCoolerSupported" ) ).toBool()
                            || values.value( QStringLiteral( "GetWaterCoolerAvailable" ) ).toBool();
      applyWaterCoolerSupported( wcSupported );
    }

    if ( values.contains( QStringLiteral( "GetHwpDynamicBoostSupported" ) ) )
      applyHwpDynamicBoostSupported( values.value( QStringLiteral( "GetHwpDynamicBoostSupported" ) ).toBool() );

    if ( values.contains( QStringLiteral( "GetSystemInfoJSON" ) ) )
    {
      const QJsonDocument sysDoc = QJsonDocument::fromJson(
        values.value( QStringLiteral( "GetSystemInfoJSON" ) ).toString().toUtf8() );
      if ( sysDoc.isObject() && !sysDoc.object().isEmpty() )
      {
        m_systemInfoLoaded = true;
        const QJsonObject sysObj = UccdClient::normalizeSystemInfoJson( sysDoc.object() );
        m_laptopModel = sysObj.value( "laptopModel" ).toString();
        m_boardName   = sysObj.value( "boardName" ).toString();
        if ( m_sidebarDeviceLabel && !m_laptopModel.isEmpty() )
          m_sidebarDeviceLabel->setText( m_laptopModel );
        if ( m_dashboardTab )
        {
          m_dashboardTab->setSystemInfo(
            sysObj.value( "cpuModel" ).toString(),
            sysObj.value( "dGpuModel" ).toString(),
            sysObj.value( "iGpuModel" ).toString() );
        }
        const bool hwCalibrated =
          m_boardName == QLatin1String( "YAOSHI Series-X6AR55xY" )
          || m_laptopModel.contains( QLatin1String( "MECHREVO YAOSHI Series-X6AR55xY" ) );
        if ( hwCalibrated != m_keyboardHardwareCalibrated )
        {
          m_keyboardHardwareCalibrated = hwCalibrated;
          syncKeyboardVisualizerLayout();
        }
        applyTccCapabilities(
          sysObj.value( "tccSupported" ).toBool( false ),
          sysObj.value( "tccMinC" ).toInt( 80 ),
          sysObj.value( "tccMaxC" ).toInt( 105 ) );
      }
    }

    const std::optional< QJsonObject > loadedProfileObj =
      ( !m_profileChanged && !m_saveOp.busy && !m_currentLoadedProfile.isEmpty() && m_profileManager )
        ? m_profileManager->profileObjectById( m_currentLoadedProfile )
        : std::nullopt;

    if ( values.contains( QStringLiteral( "GetCpuCoreCount" ) ) && m_cpuCoresSlider )
    {
      const int nCores = values.value( QStringLiteral( "GetCpuCoreCount" ) ).toInt();
      if ( nCores >= 1 )
      {
        m_cpuCoreCountLoaded = true;
        const QSignalBlocker blocker( m_cpuCoresSlider );
        m_cpuCoresSlider->setMaximum( nCores );
        if ( !m_profileChanged && !m_saveOp.busy )
        {
          int targetCores = nCores;
          if ( loadedProfileObj )
          {
            const QJsonObject cpuObj = loadedProfileObj->value( QStringLiteral( "cpu" ) ).toObject();
            if ( cpuObj.value( QStringLiteral( "enabledCores" ) ).isArray() )
              targetCores = cpuObj.value( QStringLiteral( "enabledCores" ) ).toArray().size();
            else if ( cpuObj.contains( QStringLiteral( "onlineCores" ) ) )
            {
              const int onlineCores = cpuObj.value( QStringLiteral( "onlineCores" ) ).toInt( -1 );
              if ( onlineCores > 0 )
                targetCores = onlineCores;
            }
          }
          targetCores = std::clamp( targetCores, 1, nCores );
          m_cpuCoresSlider->setValue( targetCores );
          if ( m_cpuCoresValue )
            m_cpuCoresValue->setText( QString::number( targetCores ) );
          if ( m_cpuCoreSelection )
            m_cpuCoreSelection->setLegacyCount( targetCores );
        }
      }
    }

    if ( values.contains( QStringLiteral( "GetCTGPAdjustmentSupported" ) ) )
      m_cTGPAdjustmentSupported = values.value( QStringLiteral( "GetCTGPAdjustmentSupported" ) ).toBool();
    if ( values.contains( QStringLiteral( "GetNVIDIAPowerCTRLAvailable" ) ) )
      m_nvidiaPowerCtrlAvailable = values.value( QStringLiteral( "GetNVIDIAPowerCTRLAvailable" ) ).toBool();
    if ( values.contains( QStringLiteral( "GetNVIDIAPowerCTRLDefaultPowerLimit" ) ) )
      m_gpuDefaultPowerLimit = values.value( QStringLiteral( "GetNVIDIAPowerCTRLDefaultPowerLimit" ) ).toInt();
    if ( values.contains( QStringLiteral( "GetNVIDIAPowerCTRLMaxPowerLimit" ) ) )
      m_gpuMaxPowerLimit = values.value( QStringLiteral( "GetNVIDIAPowerCTRLMaxPowerLimit" ) ).toInt();
    updateCtgpVisibility();

    int defaultPower = 0;
    int maxPower = 0;
    const bool ctgpValid = hasValidCtgpRange( defaultPower, maxPower );
    if ( m_ctgpSlider )
    {
      const bool isCustom = m_profileManager && !m_currentLoadedProfile.isEmpty()
                            && m_profileManager->isCustomProfile( m_currentLoadedProfile );
      m_ctgpSlider->setEnabled( isCustom && !readOnlyPreview && ctgpValid );
    }

    if ( m_ctgpSlider && ctgpValid && !m_currentLoadedProfile.isEmpty() )
    {
      const int sliderMin = std::max( 0, defaultPower - 50 );
      const int sliderMax = std::min( maxPower, defaultPower + 100 );
      const QSignalBlocker blocked( m_ctgpSlider );
      m_ctgpSlider->setMinimum( sliderMin );
      m_ctgpSlider->setMaximum( sliderMax );
      if ( loadedProfileObj )
      {
        const int ctgpOffset = std::clamp( loadedProfileObj->value( "nvidiaCTGPOffset" ).toInt( 0 ), -50, 100 );
        m_ctgpSlider->setValue( std::clamp( defaultPower + ctgpOffset, sliderMin, sliderMax ) );
      }
      if ( m_ctgpValueLabel )
        m_ctgpValueLabel->setText( QString::number( m_ctgpSlider->value() ) + " W" );
    }

    if ( values.contains( QStringLiteral( "GetCpuFrequencyLimitsJSON" ) ) )
    {
      int minKHz = 0;
      int maxKHz = 0;
      if ( parseValidCpuFrequencyLimits(
             values.value( QStringLiteral( "GetCpuFrequencyLimitsJSON" ) ).toString(), minKHz, maxKHz ) )
      {
        m_cpuMinFreqKHz = minKHz;
        m_cpuMaxFreqKHz = maxKHz;
        m_cpuFreqLimitsLoaded = true;
        if ( m_minFrequencySlider && m_maxFrequencySlider )
        {
          const QSignalBlocker bMin( m_minFrequencySlider );
          const QSignalBlocker bMax( m_maxFrequencySlider );
          m_minFrequencySlider->setMinimum( m_cpuMinFreqKHz );
          m_minFrequencySlider->setMaximum( m_cpuMaxFreqKHz );
          m_maxFrequencySlider->setMinimum( m_cpuMinFreqKHz );
          m_maxFrequencySlider->setMaximum( m_cpuMaxFreqKHz );
          if ( loadedProfileObj )
          {
            const QJsonObject cpuObj = loadedProfileObj->value( QStringLiteral( "cpu" ) ).toObject();
            const int reqMinKHz = cpuObj.contains( QStringLiteral( "scalingMinFrequency" ) )
              ? cpuObj.value( QStringLiteral( "scalingMinFrequency" ) ).toInt( -1 ) : -1;
            const int reqMaxKHz = cpuObj.contains( QStringLiteral( "scalingMaxFrequency" ) )
              ? cpuObj.value( QStringLiteral( "scalingMaxFrequency" ) ).toInt( -1 ) : -1;
            const int targetMin = reqMinKHz > 0
              ? std::clamp( reqMinKHz, m_cpuMinFreqKHz, m_cpuMaxFreqKHz )
              : m_cpuMinFreqKHz;
            int targetMax = reqMaxKHz > 0
              ? std::clamp( reqMaxKHz, m_cpuMinFreqKHz, m_cpuMaxFreqKHz )
              : m_cpuMaxFreqKHz;
            if ( targetMax < targetMin )
              targetMax = targetMin;
            m_minFrequencySlider->setValue( targetMin );
            m_maxFrequencySlider->setValue( targetMax );
          }
          else if ( m_maxFrequencySlider->value() < m_minFrequencySlider->value() )
          {
            m_maxFrequencySlider->setValue( m_minFrequencySlider->value() );
          }
          if ( m_minFrequencyValue )
            m_minFrequencyValue->setText( formatFreqGHz( m_minFrequencySlider->value() ) );
          if ( m_maxFrequencyValue )
            m_maxFrequencyValue->setText( formatFreqGHz( m_maxFrequencySlider->value() ) );
        }
      }
    }

    if ( values.contains( QStringLiteral( "GetPowerDeviceSettingsJSON" ) ) )
    {
      const QJsonDocument pdDoc = QJsonDocument::fromJson(
        values.value( QStringLiteral( "GetPowerDeviceSettingsJSON" ) ).toString().toUtf8() );
      if ( pdDoc.isObject() && !pdDoc.object().isEmpty() )
      {
        const QJsonObject pdLid = pdDoc.object().value( "lid" ).toObject();
        if ( pdLid.contains( "turnOffKeyboardBacklightOnLidClose" ) )
          m_cachedDefaultLidOffKbd = pdLid.value( "turnOffKeyboardBacklightOnLidClose" ).toBool( true );
        if ( pdLid.contains( "turnOffWaterCoolerLedOnLidClose" ) )
          m_cachedDefaultLidOffWcLed = pdLid.value( "turnOffWaterCoolerLedOnLidClose" ).toBool( false );
        m_lidDefaultsLoaded = true;
      }
      if ( loadedProfileObj )
      {
        const QJsonObject lidObj = loadedProfileObj->value( QStringLiteral( "lid" ) ).toObject();
        if ( m_profileLidOffKbd && !lidObj.contains( QStringLiteral( "turnOffKeyboardBacklightOnLidClose" ) ) )
        {
          const QSignalBlocker b( m_profileLidOffKbd );
          m_profileLidOffKbd->setChecked( m_cachedDefaultLidOffKbd );
        }
        if ( m_profileLidOffWcLed && !lidObj.contains( QStringLiteral( "turnOffWaterCoolerLedOnLidClose" ) ) )
        {
          const QSignalBlocker b( m_profileLidOffWcLed );
          m_profileLidOffWcLed->setChecked( m_cachedDefaultLidOffWcLed );
        }
      }
    }

    if ( values.contains( QStringLiteral( "GetDisplayModesJSON" ) ) )
    {
      const QJsonDocument doc = QJsonDocument::fromJson(
        values.value( QStringLiteral( "GetDisplayModesJSON" ) ).toString().toUtf8() );
      if ( doc.isObject() )
      {
        const QJsonObject root = doc.object();
        const QJsonObject activeMode = root.value( QStringLiteral( "activeMode" ) ).toObject();
        const int activeX = activeMode.value( QStringLiteral( "xResolution" ) ).toInt( 0 );
        const int activeY = activeMode.value( QStringLiteral( "yResolution" ) ).toInt( 0 );
        const QJsonArray displayModes = root.value( QStringLiteral( "displayModes" ) ).toArray();
        std::set< int > uniqueRates;
        auto collectRates = [&uniqueRates]( const QJsonArray &arr ) {
          for ( const auto &v : arr )
          {
            if ( !v.isDouble() )
              continue;
            const double d = v.toDouble();
            if ( std::isfinite( d ) && d >= 1.0 && d <= 1000.0 )
            {
              const int hz = qRound( d );
              if ( hz > 0 )
                uniqueRates.insert( hz );
            }
          }
        };
        collectRates( activeMode.value( QStringLiteral( "refreshRates" ) ).toArray() );
        bool matchedActiveRes = false;
        if ( activeX > 0 && activeY > 0 )
        {
          for ( const auto &modeVal : displayModes )
          {
            const QJsonObject modeObj = modeVal.toObject();
            if ( modeObj.value( QStringLiteral( "xResolution" ) ).toInt( 0 ) == activeX &&
                 modeObj.value( QStringLiteral( "yResolution" ) ).toInt( 0 ) == activeY )
            {
              collectRates( modeObj.value( QStringLiteral( "refreshRates" ) ).toArray() );
              matchedActiveRes = true;
            }
          }
        }
        if ( !matchedActiveRes )
        {
          for ( const auto &modeVal : displayModes )
            collectRates( modeVal.toObject().value( QStringLiteral( "refreshRates" ) ).toArray() );
        }
        if ( !uniqueRates.empty() )
        {
          m_supportedRefreshRates.clear();
          for ( int hz : uniqueRates )
            m_supportedRefreshRates.push_back( hz );
          const int currentHz = m_profileRefreshRate ? m_profileRefreshRate->currentData().toInt() : 0;
          rebuildRefreshRateCombo( currentHz );
        }
      }
    }
  } );
}

void MainWindow::rebuildRefreshRateCombo( int selectedHz )
{
  if ( !m_profileRefreshRate )
    return;
  const QSignalBlocker blocked( m_profileRefreshRate );
  m_profileRefreshRate->clear();
  m_profileRefreshRate->addItem( QStringLiteral( "Do not change" ), 0 );
  for ( int hz : m_supportedRefreshRates )
    m_profileRefreshRate->addItem( QStringLiteral( "%1 Hz" ).arg( hz ), hz );
  if ( selectedHz > 0 && !m_supportedRefreshRates.contains( selectedHz ) )
  {
    const QString suffix = m_supportedRefreshRates.isEmpty()
      ? QStringLiteral( "%1 Hz (unverified)" )
      : QStringLiteral( "%1 Hz (unsupported)" );
    m_profileRefreshRate->addItem( suffix.arg( selectedHz ), selectedHz );
  }
  const int idx = m_profileRefreshRate->findData( selectedHz );
  m_profileRefreshRate->setCurrentIndex( qMax( 0, idx ) );
}

bool MainWindow::hasValidCtgpRange( int &defaultPower, int &maxPower ) const
{
  if ( !m_cTGPAdjustmentSupported || !m_nvidiaPowerCtrlAvailable )
    return false;
  if ( m_gpuDefaultPowerLimit <= 0 || m_gpuMaxPowerLimit < m_gpuDefaultPowerLimit )
    return false;
  defaultPower = m_gpuDefaultPowerLimit;
  maxPower = m_gpuMaxPowerLimit;
  return true;
}

void MainWindow::updateCtgpVisibility()
{
  int defaultPower = 0;
  int maxPower = 0;
  const bool visible = hasValidCtgpRange( defaultPower, maxPower );

  if ( m_ctgpHeader )
    m_ctgpHeader->setVisible( visible );
  if ( m_ctgpLabel )
    m_ctgpLabel->setVisible( visible );
  if ( m_ctgpWidget )
    m_ctgpWidget->setVisible( visible );
}

void MainWindow::markChanged()
{
  m_profileChanged = true;
  ++m_profileDirtyGen;
  updateButtonStates();
}

void MainWindow::updateButtonStates( void)
{
  const bool canMutate = !readOnlyPreview
                         && m_UccdClient && m_UccdClient->isConnected()
                         && m_profileCombo && m_profileCombo->currentIndex() >= 0;

  // Update profile page buttons if available
  if ( m_applyButton )
    m_applyButton->setEnabled( canMutate && !m_applyOp.busy && !m_pendingApplyWatcher );
  if ( m_copyProfileButton )
    m_copyProfileButton->setEnabled( canMutate && !m_saveOp.busy );
  if ( m_removeProfileButton )
  {
    const bool isCustom = m_profileManager && m_profileCombo
                          && m_profileManager->isCustomProfile( m_profileCombo->currentData().toString() );
    m_removeProfileButton->setEnabled( canMutate && isCustom && !m_saveOp.busy );
  }
  if ( m_saveButton )
    m_saveButton->setEnabled( canMutate && !m_saveOp.busy );

  // Delegate fan profile button states to FanControlTab
  if ( m_fanControlTab )
  {
    m_fanControlTab->setMutationBusy( m_fanMutationOp.busy );
    m_fanControlTab->updateButtonStates( m_UccdClient && m_UccdClient->isConnected() );
    if ( m_fanApplyOp.busy && m_fanControlTab->applyButton() )
      m_fanControlTab->applyButton()->setEnabled( false );
  }

  updateKeyboardProfileButtonStates();
}

bool MainWindow::isFanMutationBusy() const
{
  return m_fanMutationOp.busy || ( m_fanControlTab && m_fanControlTab->isRenameBusy() );
}

QString MainWindow::buildProfileJSON() const
{
  const QString profileId   = m_profileCombo->currentData().toString();
  const QString editedName  = ( m_profileCombo->lineEdit()
                                ? m_profileCombo->lineEdit()->text()
                                : m_profileCombo->currentText() ).trimmed();
  const QString profileName = !editedName.isEmpty()
                                ? editedName
                                : m_profileCombo->itemText( m_profileCombo->currentIndex() );
  const QJsonObject existingObj = m_profileManager
    ? m_profileManager->profileObjectById( profileId ).value_or( QJsonObject() )
    : QJsonObject();
  const QJsonObject existingCpu = existingObj.value( "cpu" ).toObject();

  auto stripLegacyChargingKeys = []( QJsonObject &obj ) {
    for ( const char *legacyKey : {
              "chargingProfile",
              "chargeType",
              "chargingPriority",
              "chargeStartThreshold",
              "chargeEndThreshold",
              "charging" } )
    {
      obj.remove( QString::fromLatin1( legacyKey ) );
    }
  };
  QJsonObject profileObj = existingObj;
  // Charging lives outside per-profile JSON (global battery settings); strip legacy keys on save.
  stripLegacyChargingKeys( profileObj );
  profileObj["id"]          = profileId;
  profileObj["name"]        = profileName;
  profileObj["description"] = m_descriptionEdit->toPlainText();

  // Brightness
  QJsonObject displayObj = existingObj.value( "display" ).toObject();
  const bool useBrightness = m_setBrightnessCheckBox->isChecked();
  displayObj["useBrightness"] = useBrightness;
  if ( useBrightness )
    displayObj["brightness"] = m_brightnessSlider->value();
  const int refreshHz = m_profileRefreshRate->currentData().toInt();
  displayObj["useRefRate"] = refreshHz > 0;
  displayObj["refreshRate"] = refreshHz > 0 ? refreshHz : -1;
  if ( m_profileLidCloseAction )
  {
    const QString lidAction = m_profileLidCloseAction->currentData().toString();
    if ( lidAction.isEmpty() )
      displayObj.remove( QStringLiteral( "lidCloseAction" ) );
    else
      displayObj["lidCloseAction"] = lidAction;
  }
  profileObj["display"] = displayObj;

  // Fan - embed cached fan profile tables without blocking the UI thread on synchronous D-Bus reads (#71)
  const QJsonObject existingFanObj = existingObj.value( "fan" ).toObject();
  QJsonObject fanObj = existingFanObj;
  const QString fanProfileId = m_profileFanProfileCombo->currentIndex() < 0
      ? existingFanObj.value( "fanProfile" ).toString()
      : m_profileFanProfileCombo->currentData().toString();
  QString fanProfileJSON = m_profileManager
    ? m_profileManager->cachedFanProfile( fanProfileId ).value_or( QString() )
    : QString();
  bool copiedTablesFromProfile = false;
  if ( !fanProfileJSON.isEmpty() && fanProfileJSON != "{}" )
  {
    QJsonDocument fanDoc = QJsonDocument::fromJson( fanProfileJSON.toUtf8() );
    if ( fanDoc.isObject() )
    {
      QJsonObject fp = fanDoc.object();
      for ( const char *key : { "tableCPU", "tableGPU", "tablePump", "tableWaterCoolerFan" } )
      {
        const QString k = QString::fromLatin1( key );
        if ( fp.contains( k ) )
          fanObj[k] = fp.value( k );
        else
          fanObj.remove( k );
      }
      copiedTablesFromProfile = true;
    }
  }
  if ( !copiedTablesFromProfile && m_profileManager
       && m_profileManager->resolveFanProfileId( existingFanObj.value( "fanProfile" ).toString() ) != fanProfileId )
  {
    for ( const char *key : { "tableCPU", "tableGPU", "tablePump", "tableWaterCoolerFan" } )
      fanObj.remove( QString::fromLatin1( key ) );
  }
  // Carry manual settings from the cached running profile snapshot, or the selected saved profile (#71).
  QJsonObject sourceFan;
  if ( m_profileManager && m_currentLoadedProfile == m_profileManager->activeProfileId() )
  {
    if ( auto runtime = m_profileManager->activeProfileSnapshot( m_currentLoadedProfile ) )
      sourceFan = runtime->value( QStringLiteral( "fan" ) ).toObject();
  }
  else if ( m_currentLoadedProfile == profileId )
  {
    sourceFan = existingFanObj;
  }
  else if ( m_profileManager )
  {
    sourceFan = m_profileManager->profileObjectById( m_currentLoadedProfile ).value_or( QJsonObject() )["fan"].toObject();
  }
  if ( sourceFan.isEmpty() && !existingFanObj.isEmpty() )
    sourceFan = existingFanObj;
  const int rawManualFan = sourceFan.value("manualFanSpeed").toInt(-1);
  fanObj["manualFanSpeed"] = (rawManualFan >= 0 && rawManualFan <= 100) ? rawManualFan : -1;
  const int rawManualPump = sourceFan.value("manualPumpVoltage").toInt(-1);
  // 12V pump code (1) is hardware-forbidden; only Off(4), 7V(2), 8V(3), 11V(0) are valid.
  fanObj["manualPumpVoltage"] = (rawManualPump == 0 || rawManualPump == 2
                                 || rawManualPump == 3 || rawManualPump == 4)
                                  ? rawManualPump
                                  : -1;
  fanObj["fanProfile"]       = fanProfileId;
  fanObj["sameSpeed"]        = m_sameFanSpeedCheckBox   ? m_sameFanSpeedCheckBox->isChecked()   : true;
  fanObj["autoControlWC"]    = m_autoWaterControlCheckBox ? m_autoWaterControlCheckBox->isChecked() : true;
  const bool isActiveForWc = !m_profileManager || m_profileManager->activeProfileId().isEmpty()
                             || m_currentLoadedProfile == m_profileManager->activeProfileId();
  fanObj["enableWaterCooler"] = ( isActiveForWc && m_fanControlTab )
                                  ? m_fanControlTab->isWaterCoolerEnabled()
                                  : m_loadedProfileWaterCoolerEnabled;
  profileObj["fan"] = fanObj;

  // CPU
  QJsonObject cpuObj = existingCpu;
  if ( !m_cpuCoreCountLoaded && existingCpu.contains( "onlineCores" ) )
    cpuObj["onlineCores"]              = existingCpu.value( "onlineCores" );
  else
    cpuObj["onlineCores"]              = m_cpuCoresSlider->value();
  m_cpuCoreSelection->writeProfile(cpuObj);
  const QString selectedGovernor = ( m_governorCombo && m_governorCombo->count() > 0 )
                                     ? m_governorCombo->currentData().toString()
                                     : QString();
  cpuObj["governor"]                   = selectedGovernor.isEmpty()
                                           ? existingCpu.value( "governor" ).toString()
                                           : selectedGovernor;
  const QString selectedEpp = ( m_eppCombo && m_eppCombo->count() > 0 )
                                ? m_eppCombo->currentData().toString()
                                : QString();
  cpuObj["energyPerformancePreference"] = selectedEpp.isEmpty()
                                            ? existingCpu.value( "energyPerformancePreference" ).toString()
                                            : selectedEpp;
  if ( !m_cpuFreqLimitsLoaded
       && ( existingCpu.contains( "scalingMinFrequency" ) || existingCpu.contains( "scalingMaxFrequency" ) ) )
  {
    if ( existingCpu.contains( "scalingMinFrequency" ) )
      cpuObj["scalingMinFrequency"] = existingCpu.value( "scalingMinFrequency" );
    if ( existingCpu.contains( "scalingMaxFrequency" ) )
      cpuObj["scalingMaxFrequency"] = existingCpu.value( "scalingMaxFrequency" );
  }
  else
  {
    const int cpuMinFreqKHz = std::min( m_cpuMinFreqKHz, m_cpuMaxFreqKHz );
    const int cpuMaxFreqKHz = std::max( m_cpuMinFreqKHz, m_cpuMaxFreqKHz );
    const int scalingMinFreq = std::clamp( m_minFrequencySlider->value(), cpuMinFreqKHz, cpuMaxFreqKHz );
    const int scalingMaxFreq = std::max(
        scalingMinFreq,
        std::clamp( m_maxFrequencySlider->value(), cpuMinFreqKHz, cpuMaxFreqKHz ) );
    cpuObj["scalingMinFrequency"]         = scalingMinFreq;
    cpuObj["scalingMaxFrequency"]         = scalingMaxFreq;
  }
  if ( m_hwpDynamicBoostCheckBox && m_hwpDynamicBoostSupported )
  {
    cpuObj["hwpDynamicBoost"]           = m_hwpDynamicBoostCheckBox->isChecked();
  }
  else if ( existingCpu.contains( "hwpDynamicBoost" ) && existingCpu.value( "hwpDynamicBoost" ).isBool() )
  {
    cpuObj["hwpDynamicBoost"] = existingCpu.value( "hwpDynamicBoost" );
  }
  if ( m_tccSupported && m_cpuMaxTempCheckBox && m_cpuMaxTempSlider )
  {
    if ( m_cpuMaxTempCheckBox->isChecked() )
      cpuObj["maxTempC"] = std::clamp( m_cpuMaxTempSlider->value(), m_tccMinC, m_tccMaxC );
    else
      cpuObj.remove( QStringLiteral( "maxTempC" ) );
  }
  else if ( existingCpu.contains( "maxTempC" ) && existingCpu.value( "maxTempC" ).isDouble() )
  {
    cpuObj["maxTempC"] = existingCpu.value( "maxTempC" );
  }
  profileObj["cpu"] = cpuObj;

  // ODM Power Limits (TDP)
  const std::vector< int > hardwareLimits = m_profileManager
    ? m_profileManager->getHardwarePowerLimits()
    : std::vector< int >{};
  const QSlider *const tdpSliders[3] = {
    m_odmPowerLimit1Slider,
    m_odmPowerLimit2Slider,
    m_odmPowerLimit3Slider
  };
  const std::size_t supportedTdpCount = std::min< std::size_t >( hardwareLimits.size(), 3 );
  if ( supportedTdpCount > 0 )
  {
    std::vector< int > effMax( supportedTdpCount, 500 );
    for ( std::size_t i = supportedTdpCount; i-- > 0; )
    {
      const int hwMax = std::clamp( hardwareLimits[i], 1, 500 );
      effMax[i] = ( i + 1 < supportedTdpCount ) ? std::min( hwMax, effMax[i + 1] ) : hwMax;
    }
    QJsonArray tdpArray;
    int prevTdp = 0;
    for ( std::size_t i = 0; i < supportedTdpCount; ++i )
    {
      if ( !tdpSliders[i] )
        break;
      const int rawVal = tdpSliders[i]->value();
      if ( rawVal <= 0 )
        break;
      int clamped = std::clamp( rawVal, 1, effMax[i] );
      if ( prevTdp > 0 && clamped < prevTdp )
        clamped = prevTdp;
      clamped = std::clamp( clamped, 1, effMax[i] );
      tdpArray.append( clamped );
      prevTdp = clamped;
    }
    if ( !tdpArray.isEmpty() )
    {
      QJsonObject odmObj = existingObj.value( QStringLiteral( "odmPowerLimits" ) ).toObject();
      odmObj[QStringLiteral( "tdpValues" )] = tdpArray;
      profileObj[QStringLiteral( "odmPowerLimits" )] = odmObj;
    }
    else
    {
      profileObj.remove( QStringLiteral( "odmPowerLimits" ) );
    }
  }

  // GPU Power (cTGP) - embed cTGP offset directly in the profile
  int ctgpDefaultPower = 0;
  int ctgpMaxPower = 0;
  if ( m_ctgpSlider && hasValidCtgpRange( ctgpDefaultPower, ctgpMaxPower ) )
  {
    const int sliderMin = std::max( 0, ctgpDefaultPower - 50 );
    const int sliderMax = std::min( ctgpMaxPower, ctgpDefaultPower + 100 );
    const int sliderValue = std::clamp( m_ctgpSlider->value(), sliderMin, sliderMax );
    const int ctgpOffset = std::clamp( sliderValue - ctgpDefaultPower, -50, 100 );
    profileObj["nvidiaCTGPOffset"] = ctgpOffset;
  }
  else if ( existingObj.contains( "nvidiaCTGPOffset" ) )
  {
    profileObj["nvidiaCTGPOffset"] = existingObj.value( "nvidiaCTGPOffset" );
  }
  if ( existingObj.contains( "nvidiaDynamicBoostW" ) )
    profileObj["nvidiaDynamicBoostW"] = existingObj.value( "nvidiaDynamicBoostW" );

  // Keyboard - only store the profile reference, not the full state data
  // Full per-key states live in customKeyboardProfiles managed by uccd.
  QString keyboardProfileId  = m_profileKeyboardProfileCombo->currentData().toString();
  QJsonObject keyboardObj = existingObj.value( QStringLiteral( "keyboard" ) ).toObject();
  if ( m_keyboardBrightnessSlider )
    keyboardObj["brightness"] = m_keyboardBrightnessSlider->value();
  if ( keyboardProfileId.isEmpty() )
    keyboardObj.remove( QStringLiteral( "keyboardProfileId" ) );
  else
    keyboardObj[QStringLiteral( "keyboardProfileId" )] = keyboardProfileId;
  profileObj["keyboard"]               = keyboardObj;
  profileObj["selectedKeyboardProfile"] = keyboardProfileId;

  if ( m_profileLidOffKbd || m_profileLidOffWcLed )
  {
    QJsonObject lidObj = existingObj.value( QStringLiteral( "lid" ) ).toObject();
    if ( m_profileLidOffKbd )
      lidObj["turnOffKeyboardBacklightOnLidClose"] = m_profileLidOffKbd->isChecked();
    if ( m_profileLidOffWcLed )
      lidObj["turnOffWaterCoolerLedOnLidClose"] = m_profileLidOffWcLed->isChecked();
    profileObj["lid"] = lidObj;
  }

  return QString::fromUtf8( QJsonDocument( profileObj ).toJson( QJsonDocument::Compact ) );
}

void MainWindow::onApplyClicked()
{
  const bool canMutate = !readOnlyPreview
                         && m_UccdClient && m_UccdClient->isConnected()
                         && m_profileCombo && m_profileCombo->currentIndex() >= 0;
  if ( !canMutate )
    return;
  if ( m_selectedProfileIndex < 0 )
  {
    statusBar()->showMessage( "No profile selected" );
    return;
  }
  if ( m_applyOp.busy || m_pendingApplyWatcher )
    return;

  const QString appliedName = m_profileCombo->currentText();
  const bool isActiveForWc = !m_profileManager || m_profileManager->activeProfileId().isEmpty()
                             || m_currentLoadedProfile == m_profileManager->activeProfileId();
  const bool targetWcEnable = ( isActiveForWc && m_fanControlTab )
                                ? m_fanControlTab->isWaterCoolerEnabled()
                                : m_loadedProfileWaterCoolerEnabled;
  const QString profileJSON = buildProfileJSON();
  if ( m_applyButton )
    m_applyButton->setEnabled( false );
  statusBar()->showMessage( QStringLiteral( "Applying profile: " ) + appliedName + QStringLiteral( "…" ) );

  const quint64 applyGen = m_applyOp.begin();
  m_pendingApplyWatcher = m_profileManager->getClient()->applyProfileAsync(
    profileJSON.toStdString(),
    this,
    [this, appliedName, applyGen, targetWcEnable]( bool ok, const QString &err ) {
      if ( m_closing || !m_applyOp.isCurrent( applyGen ) )
        return;
      m_applyOp.finish( applyGen );
      m_pendingApplyWatcher.clear();
      updateButtonStates();
      if ( !ok )
      {
        if ( m_profileManager && !m_profileChanged && !m_saveOp.busy )
        {
          const QString activeId = m_profileManager->activeProfileId();
          if ( m_profileCombo )
          {
            int activeIdx = !activeId.isEmpty() ? m_profileCombo->findData( activeId ) : -1;
            if ( activeIdx < 0 )
              activeIdx = m_profileManager->activeProfileIndex();
            if ( activeIdx >= 0 && activeIdx < m_profileCombo->count() )
            {
              const QSignalBlocker blockCombo( m_profileCombo );
              m_profileCombo->setCurrentIndex( activeIdx );
              m_selectedProfileIndex = activeIdx;
            }
          }
          if ( !activeId.isEmpty() )
            loadProfileDetails( activeId );
        }
        const QString msg = err.isEmpty()
          ? QStringLiteral( "Failed to apply profile: %1" ).arg( appliedName )
          : QStringLiteral( "Failed to apply profile %1: %2" ).arg( appliedName, err );
        statusBar()->showMessage( msg, 5000 );
        return;
      }

      // Only re-send water cooler enable state if the target state differs from the current applied state.
      if ( m_waterCoolerSupported && m_fanControlTab && !m_fanControlTab->isWaterCoolerEnableBusy()
           && targetWcEnable != m_fanControlTab->lastAppliedWaterCoolerEnabled() )
        m_fanControlTab->sendWaterCoolerEnable( targetWcEnable );

      statusBar()->showMessage( QStringLiteral( "Profile applied: " ) + appliedName );
    } );
}

void MainWindow::onSaveClicked()
{
  if ( readOnlyPreview || m_saveOp.busy || !m_UccdClient || !m_UccdClient->isConnected() )
    return;
  if ( !m_profileManager || !m_profileCombo )
    return;

  const QString profileId = m_profileCombo->currentData().toString();
  if ( profileId.isEmpty() )
    return;
  const bool isCustom = m_profileManager->isCustomProfile( profileId );

  // Update stateMap for both checked power-state buttons and unchecked buttons previously mapped to this profile.
  std::map< QString, QString > stateMapUpdates;
  const auto syncStateButton = [&]( const QString &stateKey, const QPushButton *btn ) {
    if ( !btn )
      return;
    if ( btn->isChecked() )
      stateMapUpdates[stateKey] = profileId;
    else if ( m_profileManager->resolveStateMapToProfileId( stateKey ) == profileId )
      stateMapUpdates[stateKey] = QString();
  };
  syncStateButton( QStringLiteral( "power_ac" ), m_mainsButton );
  syncStateButton( QStringLiteral( "power_type_c" ), m_typeCButton );
  syncStateButton( QStringLiteral( "power_bat" ), m_batteryButton );
  syncStateButton( QStringLiteral( "power_wc" ), m_waterCoolerButton );

  if ( !isCustom && stateMapUpdates.empty() )
  {
    m_profileChanged = false;
    statusBar()->showMessage( QStringLiteral( "Built-in profile updated" ) );
    updateButtonStates();
    return;
  }

  const quint64 saveGen = m_saveOp.begin();
  const quint64 savedDirtyGen = m_profileDirtyGen;
  updateButtonStates();

  auto finishSave = [this, profileId, saveGen, savedDirtyGen]( bool ok, const QString &err ) {
    if ( m_closing || !m_saveOp.isCurrent( saveGen ) )
      return;
    m_saveOp.finish( saveGen );
    if ( ok )
    {
      if ( m_profileDirtyGen == savedDirtyGen )
        m_profileChanged = false;
      statusBar()->showMessage( QStringLiteral( "Profile saved successfully" ) );
    }
    else
    {
      if ( m_currentLoadedProfile == profileId )
        m_profileChanged = true;
      const QString msg = err.isEmpty()
        ? QStringLiteral( "Failed to save profile" )
        : QStringLiteral( "Error: %1" ).arg( err );
      statusBar()->showMessage( msg, 5000 );
    }
    updateButtonStates();
  };

  // Run SetBatchStateMap strictly after SaveCustomProfile succeeds so a failed save never mutates stateMap.
  if ( isCustom )
  {
    m_profileManager->saveProfileAsync( buildProfileJSON(), this,
      [this, saveGen, stateMapUpdates, finishSave]( bool ok, const QString &err ) {
        if ( m_closing || !m_saveOp.isCurrent( saveGen ) )
          return;
        if ( !ok || stateMapUpdates.empty() || !m_profileManager )
        {
          finishSave( ok, err );
          return;
        }
        m_profileManager->setBatchStateMapAsync( stateMapUpdates, this, finishSave );
      } );
  }
  else
  {
    m_profileManager->setBatchStateMapAsync( stateMapUpdates, this, finishSave );
  }
}

void MainWindow::onSaveFanProfilesClicked()
{
  // Save fan profiles via DBus (status message emitted upon async completion)
  saveFanPoints();
}

void MainWindow::onCopyProfileClicked()
{
  if ( readOnlyPreview || m_saveOp.busy || !m_UccdClient || !m_UccdClient->isConnected() )
    return;
  if ( !m_profileManager || !m_profileCombo )
    return;
  QString current = m_profileCombo->currentText();

  // Strip " [Built-in]" suffix if present (built-in profiles shouldn't keep this marker when copied)
  if ( current.endsWith( " [Built-in]" ) )
    current = current.left( current.size() - 11 ); // 11 is length of " [Built-in]"

  // Allow copying any profile (built-in or custom)
  QString profileId = m_profileCombo->currentData().toString();
  auto objOpt = m_profileManager->profileObjectById(profileId);
  if (!objOpt) {
    QMessageBox::warning(this, "Error", "Failed to get profile data.");
    return;
  }

  QJsonObject obj = *objOpt;
  for ( const char *legacyKey : {
            "chargingProfile",
            "chargeType",
            "chargingPriority",
            "chargeStartThreshold",
            "chargeEndThreshold",
            "charging" } )
  {
    obj.remove( QString::fromLatin1( legacyKey ) );
  }

  // Generate a new unique ID for the copied profile
  const QString newId = QUuid::createUuid().toString(QUuid::WithoutBraces);
  obj["id"] = newId;

  // Generate new name: "New {name}" with optional incrementing number
  QString baseName = QString("New %1").arg(current);
  QString newName = baseName;
  int counter = 1;
  while (m_profileManager->allProfiles().contains(newName)) {
    newName = QString("%1 %2").arg(baseName).arg(counter);
    counter++;
  }

  // Set new name
  obj["name"] = newName;

  const quint64 saveGen = m_saveOp.begin();
  updateButtonStates();

  // Save asynchronously
  QString newJson = QJsonDocument(obj).toJson(QJsonDocument::Compact);
  m_profileManager->saveProfileAsync(newJson, this, [this, current, newId, newName, saveGen](bool ok, const QString &err) {
    if (m_closing || !m_saveOp.isCurrent(saveGen)) return;
    m_saveOp.finish(saveGen);
    updateButtonStates();
    if (!ok) {
      const QString msg = err.isEmpty() ? QStringLiteral("Failed to copy profile.") : err;
      statusBar()->showMessage( msg, 5000 );
      auto *warnBox = new QMessageBox(QMessageBox::Warning, "Error", msg, QMessageBox::Ok, this);
      warnBox->setAttribute(Qt::WA_DeleteOnClose);
      warnBox->setTextFormat(Qt::PlainText);
      warnBox->open();
      return;
    }
    if (!m_profileChanged) {
      if (int newIndex = m_profileCombo->findData(newId); newIndex != -1) {
        m_profileCombo->setCurrentIndex(newIndex);
      }
    }
    statusBar()->showMessage( QString("Profile '%1' copied to '%2'").arg(current).arg(newName) );
  });
}

void MainWindow::onRemoveProfileClicked()
{
  if ( readOnlyPreview || m_saveOp.busy || !m_UccdClient || !m_UccdClient->isConnected() )
    return;
  QString currentProfile = m_profileCombo->currentText();
  QString currentProfileId = m_profileCombo->currentData().toString();

  // Check if it's a built-in profile
  if (!m_profileManager->isCustomProfile(currentProfileId)) {
    QMessageBox::information(this, "Cannot Remove",
                            "Built-in profiles cannot be removed.");
    return;
  }

  // Confirm deletion
  QPointer< MainWindow > self( this );
  QMessageBox confirmBox(
    QMessageBox::Question,
    QStringLiteral( "Remove Profile" ),
    QString( "Are you sure you want to remove the profile '%1'?" ).arg( currentProfile ),
    QMessageBox::Yes | QMessageBox::No,
    nullptr );
  confirmBox.setTextFormat( Qt::PlainText );
  const auto reply = static_cast< QMessageBox::StandardButton >( confirmBox.exec() );
  if ( !self || m_closing ) return;
  if ( m_saveOp.busy || !m_UccdClient || !m_UccdClient->isConnected() )
    return;

  if (reply == QMessageBox::Yes) {
    const quint64 saveGen = m_saveOp.begin();
    updateButtonStates();
    m_profileManager->deleteProfileAsync(currentProfileId, this,
      [this, saveGen, currentProfile](bool ok, const QString &err) {
        if (m_closing || !m_saveOp.isCurrent(saveGen)) return;
        m_saveOp.finish(saveGen);
        updateButtonStates();
        if (ok) {
          statusBar()->showMessage( QString("Profile '%1' removed").arg(currentProfile) );
        } else {
          const QString msg = err.isEmpty() ? QStringLiteral("Failed to remove profile.") : err;
          statusBar()->showMessage( msg, 5000 );
          auto *warnBox = new QMessageBox(QMessageBox::Warning, "Error", msg, QMessageBox::Ok, this);
          warnBox->setAttribute(Qt::WA_DeleteOnClose);
          warnBox->setTextFormat(Qt::PlainText);
          warnBox->open();
        }
      });
  }
}

void MainWindow::onProfileComboRenamed()
{
  if ( !m_profileCombo || !m_profileCombo->lineEdit() ) return;

  int idx = m_profileCombo->currentIndex();
  if ( idx < 0 ) return;

  QString oldName = m_profileCombo->itemText( idx );
  if ( readOnlyPreview || m_saveOp.busy || !m_UccdClient || !m_UccdClient->isConnected() ) {
    m_profileCombo->setEditText( oldName );
    return;
  }

  QString newName = m_profileCombo->currentText().trimmed();

  if ( newName.isEmpty() || newName == oldName ) {
    // Revert if empty or unchanged
    m_profileCombo->setEditText( oldName );
    return;
  }

  if ( !m_profileManager->isCustomProfile( m_profileCombo->itemData( idx ).toString() ) ) {
    // Cannot rename built-in profiles
    m_profileCombo->setEditText( oldName );
    return;
  }

  // Get profile data and update the name
  QString profileId = m_profileCombo->itemData( idx ).toString();
  if ( m_profileChanged ) {
    const QSignalBlocker blocker( m_profileCombo );
    m_profileCombo->setEditText( newName );
    statusBar()->showMessage( QString("Profile name updated to '%1' (click Save to persist)").arg( newName ), 4000 );
    return;
  }

  auto objOpt = m_profileManager->profileObjectById( profileId );
  if ( !objOpt ) {
    m_profileCombo->setEditText( oldName );
    return;
  }

  QJsonObject obj = *objOpt;
  for ( const char *legacyKey : {
            "chargingProfile",
            "chargeType",
            "chargingPriority",
            "chargeStartThreshold",
            "chargeEndThreshold",
            "charging" } )
  {
    obj.remove( QString::fromLatin1( legacyKey ) );
  }
  obj["name"] = newName;

  {
    const QSignalBlocker blocker( m_profileCombo );
    m_profileCombo->setEditText( newName );
    if ( auto *le = m_profileCombo->lineEdit() )
      le->setModified( false );
  }

  const quint64 saveGen = m_saveOp.begin();
  updateButtonStates();

  // Save with new name asynchronously (ProfileManager matches by ID and updates the name)
  QJsonDocument out( obj );
  m_profileManager->saveProfileAsync( QString::fromUtf8( out.toJson( QJsonDocument::Compact ) ), this,
    [this, saveGen, profileId, oldName, newName]( bool ok, const QString &err ) {
      if ( m_closing || !m_saveOp.isCurrent( saveGen ) ) return;
      m_saveOp.finish( saveGen );
      updateButtonStates();
      if ( !ok ) {
        if ( m_profileCombo && m_profileCombo->currentData().toString() == profileId )
          m_profileCombo->setEditText( oldName );
        statusBar()->showMessage( err.isEmpty() ? QStringLiteral( "Failed to rename profile" ) : err, 4000 );
        return;
      }
      if ( m_profileCombo ) {
        int newIdx = m_profileCombo->findData( profileId );
        if ( newIdx != -1 && m_profileCombo->currentData().toString() == profileId ) {
          const QSignalBlocker blocker( m_profileCombo );
          m_profileCombo->setCurrentIndex( newIdx );
          m_profileCombo->setEditText( newName );
          if ( auto *le = m_profileCombo->lineEdit() )
            le->setModified( false );
        }
      }
      statusBar()->showMessage( QString("Profile renamed from '%1' to '%2'").arg( oldName, newName ) );
    } );
}

void MainWindow::onKeyboardProfileComboRenamed()
{
  if ( !m_keyboardProfileCombo || !m_keyboardProfileCombo->lineEdit() ) return;

  int idx = m_keyboardProfileCombo->currentIndex();
  if ( idx < 0 ) return;

  QString oldName = m_keyboardProfileCombo->itemText( idx );
  if ( readOnlyPreview || !m_UccdClient || !m_UccdClient->isConnected() ) {
    m_keyboardProfileCombo->setEditText( oldName );
    return;
  }
  QString newName = m_keyboardProfileCombo->currentText().trimmed();

  if ( newName.isEmpty() || newName == oldName ) {
    m_keyboardProfileCombo->setEditText( oldName );
    return;
  }

  // "Default" is built-in
  QString keyboardProfileId = m_keyboardProfileCombo->itemData( idx ).toString();
  bool isCustomKeyboardProfile = false;
  for ( const auto &v : m_profileManager->customKeyboardProfilesData() ) {
    if ( v.toObject()["id"].toString() == keyboardProfileId ) {
      isCustomKeyboardProfile = true;
      break;
    }
  }
  if ( keyboardProfileId.isEmpty() || !isCustomKeyboardProfile ) {
    m_keyboardProfileCombo->setEditText( oldName );
    return;
  }

  if ( m_keyboardMutationOp.busy ) {
    m_keyboardProfileCombo->setEditText( oldName );
    statusBar()->showMessage( QStringLiteral( "Keyboard profile operation in progress; rename skipped" ), 3000 );
    return;
  }

  if ( m_keyboardProfileDirty ) {
    const QSignalBlocker blocker( m_keyboardProfileCombo );
    m_keyboardProfileCombo->setEditText( newName );
    statusBar()->showMessage( QString("Keyboard profile name updated to '%1' (click Save & Apply to persist)").arg( newName ), 4000 );
    return;
  }

  const quint64 saveGen = m_keyboardMutationOp.begin();
  updateKeyboardProfileButtonStates();

  m_profileManager->renameKeyboardProfileAsync( keyboardProfileId, newName, this,
    [this, saveGen, keyboardProfileId, oldName, newName]( bool ok, const QString &errMsg ) {
      if ( m_closing || !m_keyboardMutationOp.isCurrent( saveGen ) ) return;
      m_keyboardMutationOp.finish( saveGen );
      updateKeyboardProfileButtonStates();
      if ( !m_keyboardProfileCombo ) return;
      if ( ok ) {
        int curIdx = m_keyboardProfileCombo->findData( keyboardProfileId );
        if ( curIdx >= 0 )
          m_keyboardProfileCombo->setItemText( curIdx, newName );
        statusBar()->showMessage( QString("Keyboard profile renamed from '%1' to '%2'").arg( oldName, newName ) );
      } else {
        qWarning() << "Rename keyboard profile failed:" << errMsg;
        if ( m_keyboardProfileCombo->currentData().toString() == keyboardProfileId )
          m_keyboardProfileCombo->setEditText( oldName );
        statusBar()->showMessage( errMsg.isEmpty() ? QStringLiteral( "Failed to rename keyboard profile" ) : QStringLiteral( "Failed to rename keyboard profile: %1" ).arg( errMsg ), 3000 );
      }
    } );
}

void MainWindow::onRemoveFanProfileClicked()
{
  if ( readOnlyPreview || isFanMutationBusy() || !m_UccdClient || !m_UccdClient->isConnected() )
    return;
  if ( !m_profileManager || !m_fanControlTab || !m_fanControlTab->fanProfileCombo() )
    return;
  QString currentProfile = m_fanControlTab->fanProfileCombo()->currentText();
  QString fanProfileId = m_fanControlTab->fanProfileCombo()->currentData().toString();

  // Check if it's a built-in profile
  if ( m_fanControlTab->builtinFanProfiles().contains( fanProfileId ) ) {
    QMessageBox::information(this, "Cannot Remove",
                            "Built-in fan profiles cannot be removed.");
    return;
  }

  // Check if any system profiles reference this fan profile
  QStringList referencingProfiles;
  auto checkProfiles = [&]( const QJsonArray &profiles ) {
    for ( const auto &p : profiles )
    {
      if ( !p.isObject() ) continue;
      QJsonObject obj = p.toObject();
      QString name = obj["name"].toString();
      if ( obj.contains( "fan" ) && obj["fan"].isObject() )
      {
        QString ref = obj["fan"].toObject()["fanProfile"].toString();
        if ( ref == fanProfileId || ref == currentProfile )
          referencingProfiles << name;
      }
    }
  };
  checkProfiles( m_profileManager->defaultProfilesData() );
  checkProfiles( m_profileManager->customProfilesData() );

  // Build confirmation message
  QString confirmMessage;
  if ( !referencingProfiles.isEmpty() )
  {
    confirmMessage = QString( "The fan profile '%1' is referenced by the following system profiles:\n\n" ).arg( currentProfile );
    for ( const QString &name : referencingProfiles )
      confirmMessage += QString( "  - %1\n" ).arg( name );
    confirmMessage += "\nAre you sure you want to remove this fan profile?";
  }
  else
  {
    confirmMessage = QString( "Are you sure you want to remove the fan profile '%1'?" ).arg( currentProfile );
  }

  // Confirm deletion
  QPointer< MainWindow > self( this );
  QMessageBox msgBox( QMessageBox::Question, "Remove Fan Profile", confirmMessage,
                      QMessageBox::Yes | QMessageBox::No, nullptr );
  msgBox.setTextFormat( Qt::PlainText );
  QMessageBox::StandardButton reply = static_cast< QMessageBox::StandardButton >( msgBox.exec() );
  if ( !self || m_closing ) return;
  if ( isFanMutationBusy() || !m_UccdClient || !m_UccdClient->isConnected() )
    return;

  if (reply == QMessageBox::Yes) {
    const quint64 fanMutGen = m_fanMutationOp.begin();
    updateButtonStates();
    m_profileManager->deleteFanProfileAsync( fanProfileId, this,
      [this, fanProfileId, currentProfile, fanMutGen]( bool ok, const QString &errMsg ) {
        if ( m_closing || !m_fanMutationOp.isCurrent( fanMutGen ) ) return;
        m_fanMutationOp.finish( fanMutGen );
        updateButtonStates();
        if ( ok ) {
          if ( m_fanControlTab && m_fanControlTab->fanProfileCombo() ) {
            int idx = m_fanControlTab->fanProfileCombo()->findData( fanProfileId );
            if ( idx >= 0 ) m_fanControlTab->fanProfileCombo()->removeItem( idx );
          }
          if ( m_profileFanProfileCombo ) {
            int idx2 = m_profileFanProfileCombo->findData( fanProfileId );
            if ( idx2 == -1 ) idx2 = m_profileFanProfileCombo->findText( currentProfile );
            if ( idx2 != -1 ) {
              const int prevCurrent = m_profileFanProfileCombo->currentIndex();
              const QSignalBlocker blocker( m_profileFanProfileCombo );
              m_profileFanProfileCombo->removeItem( idx2 );
              if ( idx2 == prevCurrent ) {
                m_profileFanProfileCombo->setPlaceholderText( tr( "Fan profile unavailable" ) );
                m_profileFanProfileCombo->setCurrentIndex( -1 );
              }
            }
          }
          statusBar()->showMessage( QString("Fan profile '%1' removed").arg(currentProfile) );
        } else {
          qWarning() << "Delete fan profile failed:" << errMsg;
          auto *warnBox = new QMessageBox(
            QMessageBox::Warning, "Remove Failed",
            errMsg.isEmpty() ? QStringLiteral("Failed to remove custom fan profile.") : QStringLiteral("Failed to remove custom fan profile: %1").arg(errMsg),
            QMessageBox::Ok, this);
          warnBox->setAttribute(Qt::WA_DeleteOnClose);
          warnBox->setTextFormat(Qt::PlainText);
          warnBox->open();
        }
      } );
  }
}

void MainWindow::onFanProfileChanged(const QString& fanProfileId)
{
  auto applyJson = [this, fanProfileId](const QString &json) {
    if (m_closing || !m_fanControlTab)
      return;
    QJsonDocument doc = QJsonDocument::fromJson(json.toUtf8());
    bool hasWcFan = false;
    bool hasPump = false;
    if (doc.isObject()) {
      QJsonObject obj = doc.object();

      // Load CPU points
      if (obj.contains("tableCPU")) {
        const auto cpuPoints = parseFanCurvePoints(obj["tableCPU"].toArray());
        if (m_fanControlTab->cpuEditor() && !cpuPoints.isEmpty()) {
          QSignalBlocker block(m_fanControlTab->cpuEditor());
          m_fanControlTab->cpuEditor()->setPoints(cpuPoints);
        }
      }

      // Load GPU points
      if (obj.contains("tableGPU")) {
        const auto gpuPoints = parseFanCurvePoints(obj["tableGPU"].toArray());
        if (m_fanControlTab->gpuEditor() && !gpuPoints.isEmpty()) {
          QSignalBlocker block(m_fanControlTab->gpuEditor());
          m_fanControlTab->gpuEditor()->setPoints(gpuPoints);
        }
      }

      // Load water cooler fan points
      if (obj.contains("tableWaterCoolerFan")) {
        const auto wcFanPoints = parseFanCurvePoints(obj["tableWaterCoolerFan"].toArray());
        if (!wcFanPoints.isEmpty()) {
          hasWcFan = true;
          if (m_fanControlTab->wcFanEditor()) {
            QSignalBlocker block(m_fanControlTab->wcFanEditor());
            m_fanControlTab->wcFanEditor()->setPoints(wcFanPoints);
          }
        }
      }

      // Load pump threshold points
      if (obj.contains("tablePump")) {
        QJsonArray arr = obj["tablePump"].toArray();
        QVector<PumpCurveEditorWidget::Point> pumpPoints;
        for (const QJsonValue &v : arr) {
          if (!v.isObject()) continue;
          const QJsonObject o = v.toObject();
          const QJsonValue tempVal = o.value(QLatin1String("temp"));
          const QJsonValue speedVal = o.value(QLatin1String("speed"));
          if (!tempVal.isDouble() || !speedVal.isDouble()) continue;
          const double td = tempVal.toDouble();
          const double sd = speedVal.toDouble();
          if (!std::isfinite(td) || !std::isfinite(sd)) continue;
          if (td < -20.0 || td > 150.0 || sd < 0.0 || sd > 3.0 || std::floor(sd) != sd) continue;
          pumpPoints.append({td, static_cast<int>(sd)});
        }
        if (!pumpPoints.isEmpty()) {
          hasPump = true;
          if (m_fanControlTab->pumpEditor()) {
            QSignalBlocker block(m_fanControlTab->pumpEditor());
            m_fanControlTab->pumpEditor()->setPoints(pumpPoints);
          }
        }
      }
    }

    m_loadedFanProfileHasWaterCooler = hasWcFan || hasPump;
    if (!hasWcFan && m_fanControlTab->wcFanEditor()) {
      QVector<FanCurveEditorWidget::Point> defaultWcFanPoints;
      constexpr int count = 17;
      defaultWcFanPoints.reserve(count);
      for (int i = 0; i < count; ++i) {
        const double t = static_cast<double>(qRound(20.0 + (80.0 * i) / (count - 1)));
        const double d = static_cast<double>(qRound((100.0 * i) / (count - 1)));
        defaultWcFanPoints.append({t, d});
      }
      const QSignalBlocker blocker(m_fanControlTab->wcFanEditor());
      m_fanControlTab->wcFanEditor()->setPoints(defaultWcFanPoints);
    }
    if (!hasPump && m_fanControlTab->pumpEditor()) {
      const QVector<PumpCurveEditorWidget::Point> defaultPumpPoints = {
        {40.0, 1},
        {55.0, 2},
        {70.0, 3},
      };
      const QSignalBlocker blocker(m_fanControlTab->pumpEditor());
      m_fanControlTab->pumpEditor()->setPoints(defaultPumpPoints);
    }

    // Update the current fan profile ID
    m_currentFanProfile = fanProfileId;

    // Set editors editable only for custom profiles (those not in built-ins)
    bool isEditable = !m_fanControlTab->builtinFanProfiles().contains( fanProfileId );
    m_fanControlTab->setEditorsEditable( isEditable );

    // Update button states
    updateButtonStates();
  };

  const quint64 gen = m_fanProfileLoadOp.beginRead();
  if ( m_profileManager )
  {
    if ( const auto cached = m_profileManager->cachedFanProfile( fanProfileId ) )
    {
      applyJson( *cached );
      return;
    }
    m_profileManager->fetchBuiltinFanProfileAsync( fanProfileId, this,
      [this, fanProfileId, gen, applyJson]( const QString &json ) {
        if ( m_closing || !m_fanControlTab || !m_fanProfileLoadOp.isCurrentRead( gen )
             || !m_UccdClient || !m_UccdClient->isConnected() )
          return;
        if ( m_fanControlTab->fanProfileCombo()
             && m_fanControlTab->fanProfileCombo()->currentData().toString() != fanProfileId )
          return;
        applyJson( json );
      } );
    return;
  }

  applyJson( QStringLiteral( "{}" ) );
}

void MainWindow::reloadFanProfiles( bool notifyCurrent )
{
  const bool fanTabBusy = isFanMutationBusy() || m_fanApplyOp.busy;
  // Delegate to FanControlTab which owns the fan-control combo and builtin list
  if ( !fanTabBusy )
    m_fanControlTab->reloadFanProfiles();

  // Populate the Profiles page combo with ALL built-in + custom fan profiles regardless of Watercool filter
  if ( m_profileFanProfileCombo )
  {
    const bool preserveMissing = m_profileFanProfileCombo->currentIndex() < 0
        && m_profileFanProfileCombo->count() > 0;
    const QString prevId = m_profileFanProfileCombo->currentData().toString();
    m_profileFanProfileCombo->blockSignals(true);
    m_profileFanProfileCombo->clear();
    QStringList seenIds;
    for ( const auto &v : m_profileManager->builtinFanProfilesData() )
    {
      if ( !v.isObject() ) continue;
      QJsonObject o = v.toObject();
      QString id = o["id"].toString();
      m_profileFanProfileCombo->addItem( o["name"].toString(), id );
      seenIds.append( id );
    }
    for ( const auto &v : m_profileManager->customFanProfilesData() )
    {
      if ( !v.isObject() ) continue;
      QJsonObject o = v.toObject();
      QString id = o["id"].toString();
      if ( !seenIds.contains( id ) )
        m_profileFanProfileCombo->addItem( o["name"].toString(), id );
    }
    if ( preserveMissing || !prevId.isEmpty() )
      m_profileFanProfileCombo->setCurrentIndex( m_profileFanProfileCombo->findData( prevId ) );
    m_profileFanProfileCombo->blockSignals(false);
  }

  // Trigger change handler to update editors/buttons
  if ( notifyCurrent && !fanTabBusy )
  {
    if ( m_fanControlTab->fanProfileCombo() && m_fanControlTab->fanProfileCombo()->count() > 0 )
      onFanProfileChanged( m_fanControlTab->fanProfileCombo()->currentData().toString() );
    else
      updateButtonStates();
  }
}



void MainWindow::resetAllAsyncOps( bool includePowerMode )
{
  ++m_capabilitiesGen;
  m_capabilitiesInFlight = false;
  ++m_profileLoadGen;
  ++m_keyboardLightingGen;
  ++m_kbInfoReadGen;
  ++m_governorReadGen;
  ++m_eppReadGen;
  ++m_wcEnableReadGen;
  ++m_wcAutoControlReadGen;

  m_applyOp.reset();
  if ( m_pendingApplyWatcher )
  {
    m_pendingApplyWatcher->disconnect( this );
    m_pendingApplyWatcher->deleteLater();
    m_pendingApplyWatcher.clear();
  }

  m_fanApplyOp.reset();
  if ( m_pendingFanApplyWatcher )
  {
    m_pendingFanApplyWatcher->disconnect( this );
    m_pendingFanApplyWatcher->deleteLater();
    m_pendingFanApplyWatcher.clear();
  }

  m_fanMutationOp.reset();
  m_fanProfileLoadOp.reset();

  m_saveOp.reset();
  m_keyboardMutationOp.reset();

  m_muxOp.reset();
  m_modeButtonOp.reset();
  m_lightbarPowerLimitOp.reset();
  if ( includePowerMode || m_powerModeOp.busy )
    m_powerModeOp.reset();
}

void MainWindow::onUccdConnectionChanged( bool connected )
{
  qDebug() << "[MainWindow] uccd connection changed:" << connected;

  if ( !connected )
  {
    if ( m_connectionLabel )
      m_connectionLabel->setText(
        m_resumingFromSleep ? QStringLiteral( "Resuming from sleep…" ) : QStringLiteral( "Profile: —" ) );
  }
  else
  {
    // When connected, display the active profile name
    updateConnectionStatusLabel();
  }

  const bool keyboardEditable = connected && m_UccdClient && m_UccdClient->isConnected() && !readOnlyPreview;
  if ( m_keyboardBrightnessSlider )
    m_keyboardBrightnessSlider->setEnabled( keyboardEditable );
  if ( m_keyboardColorButton )
    m_keyboardColorButton->setEnabled( keyboardEditable );
  if ( m_keyboardVisualizer )
    m_keyboardVisualizer->setEnabled( keyboardEditable );

  if ( !connected )
  {
    const bool wasMuxBusy = m_muxOp.busy;
    const bool wasModeButtonBusy = m_modeButtonOp.busy;
    const bool wasLightbarPowerLimitBusy = m_lightbarPowerLimitOp.busy;
    resetAllAsyncOps();
    m_systemInfoLoaded = false;
    m_cpuCoreCountLoaded = false;
    m_cpuFreqLimitsLoaded = false;
    m_lidDefaultsLoaded = false;

    if ( wasMuxBusy && m_muxBootModeCombo && !m_lastMuxBootMode.isEmpty() )
    {
      const QSignalBlocker blocked( m_muxBootModeCombo );
      const int prevIdx = m_muxBootModeCombo->findData( m_lastMuxBootMode );
      if ( prevIdx >= 0 )
        m_muxBootModeCombo->setCurrentIndex( prevIdx );
    }
    m_muxAvailable = false;
    if ( m_muxActiveGpuLabel )
      m_muxActiveGpuLabel->setText( QStringLiteral( "Unavailable" ) );
    if ( m_muxStatusLabel )
      m_muxStatusLabel->setText( QStringLiteral( "Daemon is disconnected." ) );

    if ( wasModeButtonBusy )
    {
      for ( auto it = m_hotkeyActionCombos.constBegin(); it != m_hotkeyActionCombos.constEnd(); ++it )
      {
        if ( QComboBox *combo = it.value() )
        {
          const QString prev = m_lastHotkeyActions.value( it.key(), defaultHotkeyAction( it.key() ) );
          const int prevIdx = combo->findData( prev );
          if ( prevIdx >= 0 )
          {
            const QSignalBlocker blocked( combo );
            combo->setCurrentIndex( prevIdx );
          }
        }
      }
    }
    m_syncedHotkeyKeys.clear();
    if ( m_modeButtonStatusLabel )
      m_modeButtonStatusLabel->setText( QStringLiteral( "Daemon is disconnected." ) );

    if ( wasLightbarPowerLimitBusy )
    {
      if ( m_lightbarPowerLimitSlider )
      {
        const QSignalBlocker blocked( m_lightbarPowerLimitSlider );
        m_lightbarPowerLimitSlider->setValue( m_lastLightbarPowerLimit );
      }
      if ( m_lightbarPowerLimitValueLabel )
        m_lightbarPowerLimitValueLabel->setText( QStringLiteral( "%1%" ).arg( m_lastLightbarPowerLimit ) );
    }
    if ( m_lightbarPowerLimitStatusLabel )
      m_lightbarPowerLimitStatusLabel->setText( QStringLiteral( "Daemon is disconnected." ) );

    updateExperimentalLockState();
    updateButtonStates();
    return;
  }

  // Reset all in-flight async ops on reconnect (including owner-change reconnects
  // without a disconnect signal) so no AsyncOpSlot stays stuck in busy == true.
  resetAllAsyncOps( /*includePowerMode=*/false );

  // Re-query capabilities that are only set at startup
  fetchStartupCapabilities();

  updateCtgpVisibility();

  if ( !m_keyboardBacklightInitialized )
    refreshKeyboardBacklightCapabilitiesAsync();
  if ( m_cpuCoreSelection && !m_cpuCoreSelection->isAvailable() )
    m_cpuCoreSelection->reloadTopology();

  // Repopulate driver-reported option lists
  const bool willReloadProfile = !m_currentLoadedProfile.isEmpty() && !m_profileChanged && !m_saveOp.busy;
  if ( !m_initializing )
    reloadFanProfiles( !willReloadProfile );
  populateGovernorCombo();
  populateEppCombo();
  if ( !m_initializing )
    refreshKeyboardLightingState();

  if ( willReloadProfile )
    loadProfileDetails( m_currentLoadedProfile );

  // Refresh button/widget enabled states
  updateButtonStates();
}

void MainWindow::onPumpPointsChanged(const QVector<PumpCurveEditorWidget::Point>& /*points*/)
{
  // Pump points changed - refresh fan control button states
  if ( m_fanControlTab )
  {
    m_fanControlTab->setMutationBusy( m_fanMutationOp.busy );
    m_fanControlTab->updateButtonStates( m_UccdClient && m_UccdClient->isConnected() );
    if ( m_fanApplyOp.busy && m_fanControlTab->applyButton() )
      m_fanControlTab->applyButton()->setEnabled( false );
  }
}

void MainWindow::onCopyFanProfileClicked()
{
  if ( readOnlyPreview || isFanMutationBusy() || !m_UccdClient || !m_UccdClient->isConnected() )
    return;
  if ( !m_profileManager || !m_fanControlTab || !m_fanControlTab->fanProfileCombo() )
    return;
  QString currentProfileId = m_fanControlTab->fanProfileCombo()->currentData().toString();

  if ( currentProfileId.isEmpty() )
    return;

  // Get the current profile name and strip " [Built-in]" suffix if present
  QString currentName = m_fanControlTab->fanProfileCombo()->currentText();

  if ( currentName.endsWith(" [Built-in]") )
    currentName = currentName.left( currentName.size() - 11 ); // 11 is length of " [Built-in]"

  const quint64 fanMutGen = m_fanMutationOp.begin();
  updateButtonStates();

  auto copyWithJson = [this, currentName, fanMutGen]( const QString &json ) {
    if ( m_closing || !m_fanMutationOp.isCurrent( fanMutGen ) )
      return;
    if ( !m_fanControlTab || !m_fanControlTab->fanProfileCombo() ) {
      m_fanMutationOp.finish( fanMutGen );
      updateButtonStates();
      return;
    }
    const QString trimmed = json.trimmed();
    if ( trimmed.isEmpty() || trimmed == QLatin1String( "{}" ) ) {
      m_fanMutationOp.finish( fanMutGen );
      updateButtonStates();
      auto *warnBox = new QMessageBox(
        QMessageBox::Warning, QStringLiteral( "Error" ),
        QStringLiteral( "Failed to get fan profile data." ), QMessageBox::Ok, this );
      warnBox->setAttribute( Qt::WA_DeleteOnClose );
      warnBox->open();
      return;
    }

    // Generate new name: "New {name}" with optional incrementing number
    QString baseName = QString( "New %1" ).arg( currentName );
    QString profileName = baseName;
    int counter = 1;
    while ( m_fanControlTab->fanProfileCombo()->findText( profileName ) != -1
            || ( m_profileFanProfileCombo && m_profileFanProfileCombo->findText( profileName ) != -1 ) ) {
      profileName = QString( "%1 %2" ).arg( baseName ).arg( counter );
      counter++;
    }

    // Save it under the new name with a new ID
    QString newId = QUuid::createUuid().toString( QUuid::WithoutBraces );
    m_profileManager->setFanProfileAsync( newId, profileName, trimmed, this,
      [this, newId, profileName, fanMutGen]( bool ok, const QString &errMsg ) {
      if ( m_closing || !m_fanMutationOp.isCurrent( fanMutGen ) ) return;
      m_fanMutationOp.finish( fanMutGen );
      updateButtonStates();
      if ( ok ) {
        if ( m_fanControlTab && m_fanControlTab->fanProfileCombo() ) {
          if ( m_fanControlTab->fanProfileCombo()->findData( newId ) == -1 )
            m_fanControlTab->fanProfileCombo()->addItem( profileName, newId );
          int newIdx = m_fanControlTab->fanProfileCombo()->findData( newId );
          if ( newIdx >= 0 )
            m_fanControlTab->fanProfileCombo()->setCurrentIndex( newIdx );
        }
        if ( m_profileFanProfileCombo && m_profileFanProfileCombo->findData( newId ) == -1 )
          m_profileFanProfileCombo->addItem( profileName, newId );
        statusBar()->showMessage( QString("Copied fan profile to '%1'").arg(profileName) );
      } else {
        qWarning() << "Copy fan profile failed:" << errMsg;
        auto *warnBox = new QMessageBox(
          QMessageBox::Warning, "Error",
          errMsg.isEmpty() ? QStringLiteral("Failed to copy profile to new custom profile.") : QStringLiteral("Failed to copy profile to new custom profile: %1").arg(errMsg),
          QMessageBox::Ok, this);
        warnBox->setAttribute(Qt::WA_DeleteOnClose);
        warnBox->setTextFormat(Qt::PlainText);
        warnBox->open();
      }
    } );
  };

  if ( const auto cached = m_profileManager->cachedFanProfile( currentProfileId );
       cached && !cached->trimmed().isEmpty() && cached->trimmed() != QLatin1String( "{}" ) )
  {
    copyWithJson( *cached );
    return;
  }

  m_profileManager->fetchBuiltinFanProfileAsync( currentProfileId, this, copyWithJson );
}

void MainWindow::onApplyFanProfilesClicked()
{
  if ( readOnlyPreview || m_fanApplyOp.busy )
    return;

  if ( !m_fanControlTab || ( !m_fanControlTab->cpuEditor() && !m_fanControlTab->gpuEditor() ) )
  {
    QMessageBox::warning( this, "No Editors", "No fan curve editors available to apply fan profiles." );
    return;
  }

  if ( !m_UccdClient || !m_UccdClient->isConnected() )
  {
    QMessageBox::warning( this, "Not connected", "Not connected to system service; cannot apply fan profiles." );
    return;
  }

  QJsonObject root;
  root[ "cpu" ] = serializeFanCurvePoints( m_fanControlTab->cpuEditor(), true );
  root[ "gpu" ] = serializeFanCurvePoints( m_fanControlTab->gpuEditor(), true );
  const bool includeWaterCooler = m_waterCoolerSupported
    && ( m_loadedFanProfileHasWaterCooler
         || ( m_fanControlTab && m_fanControlTab->isWaterCoolerMode() ) );
  if ( includeWaterCooler )
  {
    root[ "waterCoolerFan" ] = serializeFanCurvePoints( m_fanControlTab->wcFanEditor(), true );
    root[ "pump" ] = serializePumpCurvePoints( m_fanControlTab->pumpEditor(), true );
  }
  if ( !m_currentFanProfile.isEmpty() )
    root[ "fanProfileId" ] = m_currentFanProfile;

  QJsonDocument doc( root );
  QString json = QString::fromUtf8( doc.toJson( QJsonDocument::Compact ) );

  const quint64 fanApplyGen = m_fanApplyOp.begin();
  if ( m_fanControlTab && m_fanControlTab->applyButton() )
    m_fanControlTab->applyButton()->setEnabled( false );
  statusBar()->showMessage( "Applying fan profiles..." );

  m_pendingFanApplyWatcher = m_UccdClient->callBoolAsync( QStringLiteral( "ApplyFanProfiles" ), { json }, this,
    [this, fanApplyGen]( bool ok, const QString &errMsg ) {
      if ( m_closing || !m_fanApplyOp.isCurrent( fanApplyGen ) )
        return;
      m_pendingFanApplyWatcher.clear();
      m_fanApplyOp.finish( fanApplyGen );
      updateButtonStates();
      if ( ok )
      {
        statusBar()->showMessage( "Temporary fan profiles applied" );

        // Only re-send water cooler enable state if the target state differs from the current applied state.
        if ( m_waterCoolerSupported && m_fanControlTab && !m_fanControlTab->isWaterCoolerEnableBusy()
             && m_fanControlTab->isWaterCoolerEnabled() != m_fanControlTab->lastAppliedWaterCoolerEnabled() )
          m_fanControlTab->sendWaterCoolerEnable( m_fanControlTab->isWaterCoolerEnabled() );
      }
      else
      {
        qWarning() << "ApplyFanProfiles failed:" << errMsg;
        statusBar()->showMessage( "Failed to apply fan profiles", 4000 );
        auto *warnBox = new QMessageBox(
          QMessageBox::Warning, "Apply Failed",
          errMsg.isEmpty() ? QStringLiteral( "Failed to apply fan profiles. Check service logs or connection." ) : QStringLiteral( "Failed to apply fan profiles: %1" ).arg( errMsg ),
          QMessageBox::Ok, this );
        warnBox->setAttribute( Qt::WA_DeleteOnClose );
        warnBox->setTextFormat( Qt::PlainText );
        warnBox->open();
      }
    } );
}

void MainWindow::saveFanPoints()
{
  if ( readOnlyPreview || isFanMutationBusy() )
    return;
  if ( !m_profileManager || !m_fanControlTab || !m_UccdClient || !m_UccdClient->isConnected() )
    return;
  QJsonObject obj;
  obj["tableCPU"] = serializeFanCurvePoints( m_fanControlTab->cpuEditor(), false );
  obj["tableGPU"] = serializeFanCurvePoints( m_fanControlTab->gpuEditor(), false );

  const bool includeWaterCooler = m_loadedFanProfileHasWaterCooler
    || ( m_fanControlTab && m_fanControlTab->isWaterCoolerMode() );
  if ( includeWaterCooler )
  {
    obj["tableWaterCoolerFan"] = serializeFanCurvePoints( m_fanControlTab->wcFanEditor(), false );
    obj["tablePump"] = serializePumpCurvePoints( m_fanControlTab->pumpEditor(), false );
  }

  QJsonDocument doc(obj);
  QString json = doc.toJson(QJsonDocument::Compact);

  const QString currentId = m_fanControlTab->fanProfileCombo() ? m_fanControlTab->fanProfileCombo()->currentData().toString() : QString();
  const QString currentName = m_fanControlTab->fanProfileCombo() ? m_fanControlTab->fanProfileCombo()->currentText() : QString();
  if ( currentId.isEmpty() ) {
    QMessageBox::warning(this, "Save Failed", "No fan profile selected to save to.");
    return;
  }

  if ( m_fanControlTab->builtinFanProfiles().contains( currentId ) ) {
    QMessageBox::warning(this, "Save Failed", "Cannot overwrite built-in fan profile. Copy it to a custom profile first.");
    return;
  }

  const quint64 fanMutGen = m_fanMutationOp.begin();
  updateButtonStates();

  // Save into selected custom profile (by ID) asynchronously
  m_profileManager->setFanProfileAsync( currentId, currentName, json, this,
    [this, fanMutGen, currentId, includeWaterCooler]( bool ok, const QString &err ) {
      if ( m_closing || !m_fanMutationOp.isCurrent( fanMutGen ) ) return;
      m_fanMutationOp.finish( fanMutGen );
      updateButtonStates();
      if ( ok )
      {
        if ( includeWaterCooler && m_currentFanProfile == currentId )
          m_loadedFanProfileHasWaterCooler = true;
        statusBar()->showMessage( "Fan profiles saved" );
      }
      else
        statusBar()->showMessage( err.isEmpty() ? QStringLiteral( "Failed to save fan profiles" ) : err, 5000 );
    } );
}

} // namespace ucc

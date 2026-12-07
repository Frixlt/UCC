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

#include "HardwareTab.hpp"
#include "AsyncRead.hpp"
#include "DbusConstants.hpp"
#include "FluentTheme.hpp"
#include "FluentToggle.hpp"
#include "PreviewMode.hpp"
#include "SystemMonitor.hpp"

#include <QDBusConnection>
#include <QDBusMessage>
#include <QDBusPendingCallWatcher>
#include <QDBusPendingReply>
#include <QHBoxLayout>
#include <QMainWindow>
#include <QStatusBar>
#include <QVBoxLayout>

namespace ucc
{

HardwareTab::HardwareTab( SystemMonitor *systemMonitor, QWidget *parent )
  : QWidget( parent )
  , m_systemMonitor( systemMonitor )
{
  setupUI();
  connectSignals();
  initializeFromMonitor();
}

void HardwareTab::setupUI()
{
  // Quick Controls Group
  auto *quickControlsGroup=FluentTheme::createCard();
  auto *controlsLayout=new QVBoxLayout(quickControlsGroup);controlsLayout->setContentsMargins(24,18,24,18);controlsLayout->setSpacing(12);
  auto *heading=new QLabel("Hardware controls");heading->setObjectName("cardTitle");controlsLayout->addWidget(heading);
  m_webcamCheckBox=new FluentToggle("Webcam");m_fnLockCheckBox=new FluentToggle("Fn Lock");
  controlsLayout->addWidget(m_webcamCheckBox);controlsLayout->addWidget(m_fnLockCheckBox);
  auto *brightness=new QHBoxLayout;brightness->setSpacing(24);
  auto *brightnessLabel=new QLabel("Display brightness");brightnessLabel->setMinimumWidth(140);brightness->addWidget(brightnessLabel);
  m_displayBrightnessSlider=new QSlider(Qt::Horizontal);m_displayBrightnessSlider->setObjectName("displayBrightnessSlider");m_displayBrightnessSlider->setTracking(false);m_displayBrightnessSlider->setRange(0,100);m_displayBrightnessSlider->setValue(50);
  m_displayBrightnessValueLabel=new QLabel("—");m_displayBrightnessValueLabel->setMinimumWidth(40);
  brightness->addWidget(m_displayBrightnessSlider,1);brightness->addWidget(m_displayBrightnessValueLabel);FluentTheme::styleSliderRow(brightness,m_displayBrightnessValueLabel);controlsLayout->addLayout(brightness);
  m_statusLabel = new QLabel;
  m_statusLabel->setObjectName( QStringLiteral( "hardwareStatusLabel" ) );
  m_statusLabel->setWordWrap( true );
  m_statusLabel->hide();
  controlsLayout->addWidget( m_statusLabel );
  auto *ownLayout = new QVBoxLayout( this );
  ownLayout->setContentsMargins( 0, 0, 0, 0 );
  ownLayout->addWidget( quickControlsGroup );
}

void HardwareTab::connectSignals()
{
  connect(m_displayBrightnessSlider, &QSlider::sliderMoved, this, [this](int value) {
    const QString text = QString::number(value) + QLatin1Char('%');
    if (m_displayBrightnessValueLabel->text() != text)
      m_displayBrightnessValueLabel->setText(text);
  });
  // Outbound: user changes -> daemon
  connect( m_displayBrightnessSlider, &QSlider::valueChanged,
           this, &HardwareTab::onDisplayBrightnessSliderChanged );

  connect( m_webcamCheckBox, &QCheckBox::toggled,
           this, &HardwareTab::onWebcamToggled );

  connect( m_fnLockCheckBox, &QCheckBox::toggled,
           this, &HardwareTab::onFnLockToggled );

  // Inbound: daemon state -> widgets
  if ( m_systemMonitor )
  {
    connect( m_systemMonitor, &SystemMonitor::displayBrightnessChanged,
             this, &HardwareTab::onDisplayBrightnessUpdated );
    connect( m_systemMonitor, &SystemMonitor::webcamEnabledChanged,
             this, &HardwareTab::onWebcamEnabledUpdated );
    connect( m_systemMonitor, &SystemMonitor::fnLockChanged,
             this, &HardwareTab::onFnLockUpdated );
  }

  m_serviceWatcher = new QDBusServiceWatcher(
      dbusService(),
      QDBusConnection::systemBus(),
      QDBusServiceWatcher::WatchForRegistration
        | QDBusServiceWatcher::WatchForUnregistration
        | QDBusServiceWatcher::WatchForOwnerChange,
      this );
  connect( m_serviceWatcher, &QDBusServiceWatcher::serviceRegistered, this, [this]( const QString & ) {
    m_ownerProbeOp.reset();
    m_daemonConnected = true;
    refreshCapabilities();
  } );
  connect( m_serviceWatcher, &QDBusServiceWatcher::serviceUnregistered, this, [this]( const QString & ) {
    m_ownerProbeOp.reset();
    handleDaemonDisconnected();
  } );
  connect( m_serviceWatcher, &QDBusServiceWatcher::serviceOwnerChanged, this,
           [this]( const QString &, const QString &oldOwner, const QString &newOwner ) {
    m_ownerProbeOp.reset();
    if ( newOwner.isEmpty() )
    {
      handleDaemonDisconnected();
    }
    else if ( !oldOwner.isEmpty() && oldOwner != newOwner )
    {
      m_daemonConnected = true;
      m_pendingBrightnessTarget.reset();
      m_pendingWebcamTarget.reset();
      m_pendingFnLockTarget.reset();
      refreshCapabilities();
    }
  } );
  m_daemonConnected = false;
  auto bus = QDBusConnection::systemBus();
  if ( bus.isConnected() )
  {
    auto msg = QDBusMessage::createMethodCall(
        QStringLiteral( "org.freedesktop.DBus" ),
        QStringLiteral( "/org/freedesktop/DBus" ),
        QStringLiteral( "org.freedesktop.DBus" ),
        QStringLiteral( "NameHasOwner" ) );
    msg << dbusService();
    const quint64 probeGen = m_ownerProbeOp.beginRead();
    auto *watcher = new QDBusPendingCallWatcher( bus.asyncCall( msg, 1500 ), this );
    connect( watcher, &QDBusPendingCallWatcher::finished, this, [this, probeGen]( QDBusPendingCallWatcher *w ) {
      const QDBusPendingReply< bool > reply = *w;
      w->deleteLater();
      if ( !m_ownerProbeOp.isCurrentRead( probeGen ) )
        return;
      if ( reply.isValid() && reply.value() && !m_daemonConnected )
      {
        m_daemonConnected = true;
        refreshCapabilities();
      }
    } );
  }
}

void HardwareTab::initializeFromMonitor()
{
  if ( not m_systemMonitor )
    return;

  m_updatingFromMonitor = true;

  int brightness = m_systemMonitor->displayBrightness();
  if ( brightness >= 0 )
  {
    m_displayBrightnessSlider->setValue( brightness );
    m_displayBrightnessValueLabel->setText( QString::number( brightness ) + QLatin1Char( '%' ) );
  }

  m_webcamCheckBox->setChecked( m_systemMonitor->webcamEnabled() );
  m_fnLockCheckBox->setChecked( m_systemMonitor->fnLock() );
  m_webcamCheckBox->setEnabled( m_daemonConnected && m_webcamSWAvailable && !readOnlyPreview );
  m_fnLockCheckBox->setEnabled( m_daemonConnected && m_fnLockSupported && !readOnlyPreview );
  m_displayBrightnessSlider->setEnabled( m_daemonConnected && brightness >= 0 && !readOnlyPreview );

  m_updatingFromMonitor = false;

  refreshCapabilities();
}

void HardwareTab::handleDaemonDisconnected()
{
  m_daemonConnected = false;
  m_ownerProbeOp.reset();
  m_capsOp.reset();
  m_webcamSWAvailable = false;
  m_fnLockSupported = false;
  m_pendingBrightnessTarget.reset();
  m_pendingWebcamTarget.reset();
  m_pendingFnLockTarget.reset();
  if ( m_webcamCheckBox )
    m_webcamCheckBox->setEnabled( false );
  if ( m_fnLockCheckBox )
    m_fnLockCheckBox->setEnabled( false );
  if ( m_displayBrightnessSlider )
    m_displayBrightnessSlider->setEnabled( false );
}

void HardwareTab::refreshCapabilities()
{
  if ( !m_daemonConnected )
    return;
  const quint64 gen = m_capsOp.beginRead();
  readUccdBatch( this,
    { QStringLiteral( "WebcamSWAvailable" ),
      QStringLiteral( "GetFnLockSupported" ),
      QStringLiteral( "GetDisplayBrightness" ) },
    [this, gen]( const QVariantMap &caps ) {
      if ( !m_capsOp.isCurrentRead( gen ) || !m_daemonConnected )
        return;
      m_webcamSWAvailable = caps.value( QStringLiteral( "WebcamSWAvailable" ), false ).toBool();
      m_fnLockSupported = caps.value( QStringLiteral( "GetFnLockSupported" ), false ).toBool();
      bool brightnessOk = false;
      const int rawBrightness = caps.value( QStringLiteral( "GetDisplayBrightness" ), -1 ).toInt( &brightnessOk );
      const int brightness = brightnessOk ? rawBrightness : -1;
      if ( m_webcamCheckBox )
      {
        m_webcamCheckBox->setVisible( m_webcamSWAvailable );
        m_webcamCheckBox->setEnabled( m_webcamSWAvailable && !readOnlyPreview );
      }
      if ( m_fnLockCheckBox )
        m_fnLockCheckBox->setEnabled( m_fnLockSupported && !readOnlyPreview );
      if ( m_displayBrightnessSlider )
      {
        m_displayBrightnessSlider->setEnabled( brightness >= 0 && !readOnlyPreview );
        if ( brightness >= 0 && !m_displayBrightnessSlider->isSliderDown() && !m_pendingBrightnessTarget.has_value() )
        {
          m_updatingFromMonitor = true;
          if ( m_displayBrightnessSlider->value() != brightness )
            m_displayBrightnessSlider->setValue( brightness );
          if ( m_displayBrightnessValueLabel )
          {
            const QString text = QString::number( brightness ) + QLatin1Char( '%' );
            if ( m_displayBrightnessValueLabel->text() != text )
              m_displayBrightnessValueLabel->setText( text );
          }
          m_updatingFromMonitor = false;
        }
      }
    } );
}

void HardwareTab::reportControlError( const QString &message )
{
  if ( m_statusLabel )
  {
    if ( m_statusLabel->text() != message )
      m_statusLabel->setText( message );
    if ( m_statusLabel->isHidden() )
      m_statusLabel->show();
  }
  if ( auto *mainWindow = qobject_cast< QMainWindow * >( window() ) )
  {
    if ( auto *bar = mainWindow->statusBar() )
      bar->showMessage( message, 4000 );
  }
}

void HardwareTab::clearControlError()
{
  if ( m_statusLabel && !m_statusLabel->isHidden() )
  {
    m_statusLabel->clear();
    m_statusLabel->hide();
  }
}

// =====================================================================
//  Quick control slots (existing)
// =====================================================================

void HardwareTab::onDisplayBrightnessSliderChanged( int value )
{
  if ( m_updatingFromMonitor || readOnlyPreview || !m_daemonConnected )
    return;

  if ( m_displayBrightnessValueLabel )
  {
    const QString text = QString::number( value ) + QLatin1Char( '%' );
    if ( m_displayBrightnessValueLabel->text() != text )
      m_displayBrightnessValueLabel->setText( text );
  }

  if ( m_systemMonitor )
  {
    m_pendingBrightnessTarget = value;
    m_systemMonitor->setDisplayBrightness( value );
  }
}

void HardwareTab::onWebcamToggled( bool checked )
{
  if ( m_updatingFromMonitor || readOnlyPreview || !m_daemonConnected )
    return;

  if ( m_systemMonitor )
  {
    m_pendingWebcamTarget = checked;
    m_systemMonitor->setWebcamEnabled( checked );
  }
}

void HardwareTab::onFnLockToggled( bool checked )
{
  if ( m_updatingFromMonitor || readOnlyPreview || !m_daemonConnected )
    return;

  if ( m_systemMonitor )
  {
    m_pendingFnLockTarget = checked;
    m_systemMonitor->setFnLock( checked );
  }
}

void HardwareTab::onDisplayBrightnessUpdated()
{
  if ( not m_systemMonitor || m_displayBrightnessSlider->isSliderDown() )
    return;

  const int brightness = m_systemMonitor->displayBrightness();
  if ( m_pendingBrightnessTarget.has_value() )
  {
    if ( brightness != *m_pendingBrightnessTarget )
      reportControlError( QStringLiteral( "Failed to set display brightness (authorization denied or daemon error)." ) );
    else
      clearControlError();
    m_pendingBrightnessTarget.reset();
  }

  m_updatingFromMonitor = true;
  m_displayBrightnessSlider->setEnabled( m_daemonConnected && brightness >= 0 && !readOnlyPreview );
  if ( brightness >= 0 && m_displayBrightnessSlider->value() != brightness )
    m_displayBrightnessSlider->setValue( brightness );
  const QString labelText = brightness >= 0
    ? QString::number( brightness ) + QLatin1Char( '%' )
    : QStringLiteral( "—" );
  if ( m_displayBrightnessValueLabel->text() != labelText )
    m_displayBrightnessValueLabel->setText( labelText );
  m_updatingFromMonitor = false;
}

void HardwareTab::onWebcamEnabledUpdated()
{
  if ( not m_systemMonitor )
    return;

  const bool actual = m_systemMonitor->webcamEnabled();
  if ( m_pendingWebcamTarget.has_value() )
  {
    if ( actual != *m_pendingWebcamTarget )
      reportControlError( QStringLiteral( "Failed to change webcam state (authorization denied or daemon error)." ) );
    else
      clearControlError();
    m_pendingWebcamTarget.reset();
  }

  if ( m_webcamCheckBox->isChecked() != actual )
  {
    m_updatingFromMonitor = true;
    m_webcamCheckBox->setChecked( actual );
    m_updatingFromMonitor = false;
  }
}

void HardwareTab::onFnLockUpdated()
{
  if ( not m_systemMonitor )
    return;

  const bool actual = m_systemMonitor->fnLock();
  if ( m_pendingFnLockTarget.has_value() )
  {
    if ( actual != *m_pendingFnLockTarget )
      reportControlError( QStringLiteral( "Failed to change Fn Lock state (authorization denied or daemon error)." ) );
    else
      clearControlError();
    m_pendingFnLockTarget.reset();
  }

  if ( m_fnLockCheckBox->isChecked() != actual )
  {
    m_updatingFromMonitor = true;
    m_fnLockCheckBox->setChecked( actual );
    m_updatingFromMonitor = false;
  }
}

}

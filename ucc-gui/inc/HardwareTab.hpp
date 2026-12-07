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

#pragma once

#include <QWidget>
#include <QLabel>
#include <QSlider>
#include <QCheckBox>
#include <optional>

#include "AsyncOpSlot.hpp"

namespace ucc
{

class SystemMonitor;
class UccdClient;

/**
 * @brief Hardware tab widget for hardware controls
 */
class HardwareTab : public QWidget
{
    Q_OBJECT

public:
    explicit HardwareTab( SystemMonitor *systemMonitor, QWidget *parent = nullptr, UccdClient *client = nullptr );
    ~HardwareTab() override = default;

    bool isDaemonConnected() const { return m_daemonConnected; }

private slots:
    void onDisplayBrightnessSliderChanged( int value );
    void onWebcamToggled( bool checked );
    void onFnLockToggled( bool checked );
    void onConnectionStatusChanged( bool connected );

    // Feedback from daemon via SystemMonitor
    void onDisplayBrightnessUpdated();
    void onWebcamEnabledUpdated();
    void onFnLockUpdated();

private:
    void setupUI();
    void connectSignals();
    void initializeFromMonitor();
    void refreshCapabilities();
    void handleDaemonDisconnected();
    void reportControlError( const QString &message );
    void clearControlError();

    SystemMonitor *m_systemMonitor;
    UccdClient *m_uccdClient = nullptr;
    bool m_daemonConnected = false;
    bool m_updatingFromMonitor = false;
    bool m_webcamSWAvailable = false;
    bool m_fnLockSupported = false;
    AsyncOpSlot m_capsOp;

    std::optional< int > m_pendingBrightnessTarget;
    std::optional< bool > m_pendingWebcamTarget;
    std::optional< bool > m_pendingFnLockTarget;

    // Display controls
    QSlider *m_displayBrightnessSlider = nullptr;
    QLabel *m_displayBrightnessValueLabel = nullptr;

    // Quick controls
    QCheckBox *m_webcamCheckBox = nullptr;
    QCheckBox *m_fnLockCheckBox = nullptr;
    QLabel *m_statusLabel = nullptr;
};

}
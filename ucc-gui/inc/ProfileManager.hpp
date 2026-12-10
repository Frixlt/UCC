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

#include <QObject>
#include <QString>
#include <QStringList>
#include <QHash>
#include <QJsonDocument>
#include <QJsonArray>
#include <QJsonObject>
#include <memory>
#include <map>
#include <functional>
#include <optional>
#include "UccdClient.hpp"

class TestV1GuiFeatures;

namespace ucc
{

/**
 * @brief Profile management for Qt Widgets UI
 *
 * Provides profile operations with Qt signals/slots integration.
 * All profile references use IDs; names are used only for display.
 */
class ProfileManager : public QObject
{
  Q_OBJECT
  friend class ::TestV1GuiFeatures;

public:
  explicit ProfileManager( UccdClient *client = nullptr, QObject *parent = nullptr, bool deferInitialLoad = false );
  ~ProfileManager() override = default;

  // Name list for display (parallel to ID list)
  QStringList allProfiles() const { return m_allProfiles; }

  // Active profile
  QString activeProfileId() const { return m_activeProfileId; }
  QString activeProfileName() const;
  QString activeKeyboardProfileId() const { return m_activeKeyboardProfileId; }
  QString activeFanProfileId() const { return m_activeFanProfileId; }
  std::optional< bool > activeAutoControlWC() const { return m_activeAutoControlWC; }
  int activeProfileIndex() const { return m_activeProfileIndex; }
  bool isConnected() const { return m_connected; }
  UccdClient* getClient() const { return m_client; }
  QString keyboardLayout() const { return m_keyboardLayout; }

  // Data accessors for combos (id + name)
  const QJsonArray& defaultProfilesData() const { return m_defaultProfilesData; }
  const QJsonArray& customProfilesData() const { return m_customProfilesData; }

  // Fan profile data (built-in + custom, each with id + name)
  const QJsonArray& builtinFanProfilesData() const { return m_builtinFanProfilesData; }
  const QJsonArray& customFanProfilesData() const { return m_customFanProfilesData; }
  const QJsonArray& customKeyboardProfilesData() const { return m_customKeyboardProfilesData; }

  const QJsonObject &stateMap() const { return m_stateMap; }
  std::optional< QJsonObject > profileObjectById( const QString &profileId ) const;
  std::optional< QJsonObject > activeProfileSnapshot( const QString &profileId = QString() ) const;
  std::optional< QString > cachedFanProfile( const QString &fanProfileId ) const;
  void fetchBuiltinFanProfileAsync( const QString &fanProfileId, QObject *context, std::function< void( const QString & ) > callback );

  void saveProfileAsync( const QString &profileJSON, QObject *context, std::function< void( bool, const QString & ) > callback );
  void deleteProfileAsync( const QString &profileId, QObject *context, std::function< void( bool, const QString & ) > callback );
  void setKeyboardProfileAsync( const QString &keyboardProfileId, const QString &name, const QString &json, QObject *context, std::function< void( bool, const QString & ) > callback );
  void deleteKeyboardProfileAsync( const QString &keyboardProfileId, QObject *context, std::function< void( bool, const QString & ) > callback );
  void renameKeyboardProfileAsync( const QString &keyboardProfileId, const QString &newName, QObject *context, std::function< void( bool, const QString & ) > callback );
  void setFanProfileAsync( const QString &fanProfileId, const QString &name, const QString &json, QObject *context, std::function< void( bool, const QString & ) > callback );
  void deleteFanProfileAsync( const QString &fanProfileId, QObject *context, std::function< void( bool, const QString & ) > callback );
  void renameFanProfileAsync( const QString &fanProfileId, const QString &newName, QObject *context, std::function< void( bool, const QString & ) > callback );
  void setBatchStateMapAsync( const std::map< QString, QString > &entries, QObject *context, std::function< void( bool, const QString & ) > callback );

public slots:
  void refresh( bool reloadSettings = true );
  void refreshAsync( bool reloadSettings = true );
  void setActiveProfile( const QString &profileId );
  bool saveProfile( const QString &profileJSON );
  void deleteProfile( const QString &profileId );
  std::vector< int > getHardwarePowerLimits();
  bool isCustomProfile( const QString &profileId ) const;

  // ID-based lookups
  QString profileNameById( const QString &profileId ) const;

  // Fan profiles (by ID)
  QString getFanProfile( const QString &fanProfileId );

  // Keyboard profiles (by ID)
  QString getKeyboardProfile( const QString &keyboardProfileId );
  QStringList customKeyboardProfiles() const { return m_customKeyboardProfiles; }

  QString resolveStateMapToProfileId( const QString &state );

signals:
  void allProfilesChanged();
  void activeProfileChanged();
  void activeKeyboardProfileChanged( const QString &keyboardProfileId );
  void activeFanProfileChanged( const QString &fanProfileId );
  void activeProfileIndexChanged();
  void customKeyboardProfilesChanged();
  void refreshCompleted();
  void error( const QString &message );

private:
  void applyActiveProfileState( bool hasActiveProfileJson,
                                const QString &activeProfileJsonStr,
                                bool allowActiveIdUpdate,
                                bool allowStateMapFallback );
  void updateProfiles( bool forceRefresh = false );
  void onProfileChanged( const std::string &profileId,
                         const std::string &keyboardProfileId,
                         const std::string &fanProfileId );
  void onPowerStateChanged( const QString &state );
  void updateAllProfiles();
  void updateActiveProfileIndex();
  void loadCustomProfilesFromSettings();
  void loadBuiltinFanProfiles();
  void loadCustomFanProfilesFromSettings();
  void loadCustomKeyboardProfilesFromSettings();
  void prefetchBuiltinFanProfilesAsync( quint64 refreshGen, std::function< void() > done = {} );
  void reloadCustomProfilesAsync( std::function< void() > done = {} );
  void reloadCustomFanProfilesAsync( std::function< void() > done = {} );
  void reloadCustomKeyboardProfilesAsync( std::function< void() > done = {} );
  void drainPendingUnknownProfile();

  std::unique_ptr< UccdClient > m_ownedClient;
  UccdClient *m_client = nullptr;

  // Profile names (for display) and parallel ID list
  QStringList m_allProfiles;
  QStringList m_allProfileIds;      ///< parallel to m_allProfiles

  // Sub-profile names (for display)
  QStringList m_customKeyboardProfiles;

  QString m_activeProfileId;
  QString m_activeProfileDisplayName;
  QJsonObject m_activeProfileSnapshot;
  QString m_activeProfileSnapshotId;
  QString m_activeKeyboardProfileId;
  QString m_activeFanProfileId;
  QString m_pendingUnknownProfileId;
  std::optional< bool > m_activeAutoControlWC;
  QString m_powerState;
  QString m_keyboardLayout;
  int m_activeProfileIndex = -1;
  bool m_connected = false;
  std::vector< int > m_hardwarePowerLimits;

  QJsonArray m_defaultProfilesData;
  QJsonArray m_customProfilesData;
  QJsonArray m_builtinFanProfilesData;   ///< [{id, name}, ...] from daemon
  QHash< QString, QString > m_builtinFanProfileCache;
  QJsonArray m_customFanProfilesData;    ///< [{id, name, json}, ...] local
  QJsonArray m_customKeyboardProfilesData;
  QJsonObject m_stateMap;
  quint64 m_activeProfileRequestSeq = 0;
  quint64 m_profileMutationSeq = 0;
  int m_inFlightProfileMutations = 0;
  int m_inFlightCustomProfilesReloads = 0;
  int m_inFlightFullRefreshes = 0;
  quint64 m_stateMapSeq = 0;
  int m_inFlightStateMapMutations = 0;
  quint64 m_customProfilesGen = 0;
  quint64 m_customFanProfilesGen = 0;
  quint64 m_customKeyboardProfilesGen = 0;
  quint64 m_refreshGen = 0;
};

} // namespace ucc

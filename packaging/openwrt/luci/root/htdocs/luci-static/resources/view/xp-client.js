'use strict';
'require view';
'require dom';

return view.extend({
	render: function() {
		var url = 'http://' + window.location.hostname + ':6170/';
		return E('div', {}, [
			E('p', {}, [
				_('The client UI keeps its own token login:'),
				' ',
				E('a', { href: url, target: '_blank', rel: 'noopener' }, url)
			]),
			E('p', { class: 'cbi-section-descr' }, [
				_('Open the link in a new tab: the page is served on its own port and sends'),
				' ',
				_('frame-ancestors none, so it cannot be embedded here. If the address is'),
				' ',
				_('wrong, edit the listen option in /etc/config/xp-client.')
			])
		]);
	},
	handleSaveApply: null,
	handleSave: null,
	handleReset: null
});
